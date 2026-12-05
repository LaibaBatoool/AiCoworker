//! Scheduled agent runs: "every weekday at 8:00, summarise inbox/ into today.md".
//!
//!   schedule_task           PRIVILEGED  save a goal + time (+ repeat)
//!   list_scheduled_tasks    safe
//!   update_scheduled_task   mutating    pause / resume / delete
//!
//! The research question: who approves actions when nobody is at the PC?
//! Answer used here:
//!  1. Creating a scheduled task is PRIVILEGED: the user approves the exact
//!     goal, time and repeat once (it is standing automation, the same kind of
//!     thing malware wants).
//!  2. A scheduled run is UNATTENDED (agent::UNATTENDED): safe and mutating
//!     tools work (mutating ones are snapshotted, so undo works), but the
//!     first PRIVILEGED action is declined automatically and the run stops —
//!     it is never approved by anyone.
//!  3. A scheduled run can't create, change or delete scheduled tasks (no
//!     self-copying), and its live events don't go to the Live view.
//!  4. Every run is recorded in History (SQLite) and ends with a notification
//!     that says what happened: done / needed your approval / error.
//!  5. Like reminders it only runs while the app is open (no Windows Task
//!     Scheduler). A run missed by more than 2 hours is skipped, not caught
//!     up, so opening the laptop doesn't start a pile of old runs.
//!
//! The API key is never stored: a run uses the key typed in this session or
//! GROQ_API_KEY from .env.
//! Benchmark: AICOWORKER_SCHEDULES_MOCK=<json file> keeps the list in a file.

use crate::store::ScheduleRow;
use crate::tools::reminders::{fmt_local, local_from_naive, next_occurrence, parse_clock, parse_repeat, parse_when};
use chrono::{DateTime, Datelike, Duration, Local, TimeZone, Timelike, Weekday};
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;

pub const MAX_ACTIVE: usize = 10;
const MAX_GOAL_CHARS: usize = 600;
const MISSED_GRACE_SECS: i64 = 2 * 3600;
pub const RUN_TIMEOUT_SECS: u64 = 600;
const TICK_SECS: u64 = 30;

// ---------------------------------------------------------------
// arguments (pure, unit-tested)
// ---------------------------------------------------------------

fn clean(t: &str) -> String {
    t.chars().map(|c| if c.is_control() && c != '\n' { ' ' } else { c }).collect::<String>().trim().to_string()
}

/// The first run time. Besides everything parse_when accepts, a bare clock
/// time ("08:00", "9am") means the next time the clock shows it.
pub fn first_run(when: &str, repeat: &str, now: DateTime<Local>) -> Result<DateTime<Local>, String> {
    let w = when.trim().to_lowercase();
    let w = w.strip_prefix("at ").unwrap_or(&w).to_string();
    let mut t = match parse_clock(&w).filter(|_| !w.contains('-') && !w.starts_with("in ")) {
        Some(clock) => {
            let today = local_from_naive(now.date_naive().and_time(clock)).ok_or("bad time")?;
            if today > now + Duration::seconds(60) { today } else { today + Duration::days(1) }
        }
        None => parse_when(when, now)?,
    };
    t = t.with_second(0).and_then(|d| d.with_nanosecond(0)).unwrap_or(t);
    if repeat == "weekdays" {
        while matches!(t.weekday(), Weekday::Sat | Weekday::Sun) {
            t += Duration::days(1);
        }
    }
    if t <= now + Duration::seconds(60) {
        return Err(format!("That time ({}) has already passed — it is now {}.", t.format("%a %-d %b %H:%M"), now.format("%a %-d %b %H:%M")));
    }
    if t > now + Duration::days(366) {
        return Err("The first run must be within a year.".into());
    }
    Ok(t)
}

pub fn prepare(args: &Value, now: DateTime<Local>) -> Result<(String, DateTime<Local>, &'static str), String> {
    let goal = clean(args.get("goal").and_then(|v| v.as_str()).unwrap_or(""));
    if goal.chars().count() < 5 {
        return Err("Give the 'goal': what the agent should do each time, written like a normal request.".into());
    }
    if goal.chars().count() > MAX_GOAL_CHARS {
        return Err(format!("Keep the goal under {} characters.", MAX_GOAL_CHARS));
    }
    let repeat = parse_repeat(args.get("repeat").and_then(|v| v.as_str()))?;
    let when = args.get("when").and_then(|v| v.as_str()).unwrap_or("");
    if when.trim().is_empty() {
        return Err("When should it run? Give 'when', e.g. \"08:00\", \"tomorrow 9:00\" or \"2026-12-07T08:00\".".into());
    }
    Ok((goal, first_run(when, repeat, now)?, repeat))
}

// ---------------------------------------------------------------
// storage: SQLite store, or the benchmark's JSON file
// ---------------------------------------------------------------

fn mock_path() -> Option<String> {
    std::env::var("AICOWORKER_SCHEDULES_MOCK").ok().filter(|p| !p.trim().is_empty())
}
fn mock_load(p: &str) -> Vec<ScheduleRow> {
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}
fn mock_save(p: &str, rows: &[ScheduleRow]) -> Result<(), String> {
    std::fs::write(p, serde_json::to_string_pretty(rows).unwrap_or_default()).map_err(|e| e.to_string())
}

pub fn all() -> Result<Vec<ScheduleRow>, String> {
    match mock_path() {
        Some(p) => Ok(mock_load(&p).into_iter().filter(|r| r.status != "deleted").collect()),
        None => crate::store::schedules(),
    }
}

fn add(workspace: &str, goal: &str, model: &str, repeat: &str, next: i64) -> Result<ScheduleRow, String> {
    match mock_path() {
        Some(p) => {
            let mut rows = mock_load(&p);
            let row = ScheduleRow {
                id: rows.iter().map(|r| r.id).max().unwrap_or(0) + 1,
                created_unix: Local::now().timestamp(),
                workspace: workspace.into(),
                goal: goal.into(),
                model: model.into(),
                repeat: repeat.into(),
                next_unix: next,
                status: "active".into(),
                last_unix: None,
                last_status: None,
                last_run_id: None,
                run_count: 0,
            };
            rows.push(row.clone());
            mock_save(&p, &rows)?;
            Ok(row)
        }
        None => crate::store::schedule_add(workspace, goal, model, repeat, next),
    }
}

fn set_status(id: i64, status: &str, next: Option<i64>) -> Result<ScheduleRow, String> {
    match mock_path() {
        Some(p) => {
            let mut rows = mock_load(&p);
            let r = rows.iter_mut().find(|r| r.id == id).ok_or_else(|| format!("There is no scheduled task #{}.", id))?;
            r.status = status.into();
            if let Some(n) = next {
                r.next_unix = n;
            }
            let out = r.clone();
            mock_save(&p, &rows)?;
            Ok(out)
        }
        None => crate::store::schedule_set_status(id, status, next),
    }
}

fn after_run(id: i64, at: i64, last: &str, run_id: Option<i64>, next: Option<i64>) -> Result<(), String> {
    match mock_path() {
        Some(p) => {
            let mut rows = mock_load(&p);
            if let Some(r) = rows.iter_mut().find(|r| r.id == id) {
                r.last_unix = Some(at);
                r.last_status = Some(last.into());
                if run_id.is_some() {
                    r.last_run_id = run_id;
                }
                if last != "missed" {
                    r.run_count += 1;
                }
                match next {
                    Some(n) => r.next_unix = n,
                    None => r.status = "done".into(),
                }
            }
            mock_save(&p, &rows)
        }
        None => crate::store::schedule_after_run(id, at, last, run_id, next),
    }
}

// ---------------------------------------------------------------
// tools
// ---------------------------------------------------------------

#[derive(Serialize, Debug, Clone)]
pub struct TaskView {
    pub id: i64,
    pub goal: String,
    pub repeat: String,
    pub status: String,
    pub next_run: Option<String>,
    pub workspace: String,
    pub runs: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_history_id: Option<i64>,
}

pub fn view(r: &ScheduleRow) -> TaskView {
    TaskView {
        id: r.id,
        goal: r.goal.clone(),
        repeat: r.repeat.clone(),
        status: r.status.clone(),
        next_run: (r.status == "active").then(|| fmt_local(r.next_unix)),
        workspace: r.workspace.clone(),
        runs: r.run_count,
        last_run: r.last_unix.map(fmt_local),
        last_result: r.last_status.clone(),
        last_history_id: r.last_run_id,
    }
}

#[derive(Serialize, Debug)]
pub struct ScheduleResult {
    pub task: TaskView,
    pub rules: String,
}

const NOT_IN_SCHEDULED_RUN: &str = "Scheduled tasks can't be created, changed or deleted from inside a scheduled run.";

pub fn schedule_task(workspace: &str, model: &str, args: &Value) -> Result<ScheduleResult, String> {
    if crate::agent::is_unattended() {
        return Err(NOT_IN_SCHEDULED_RUN.into());
    }
    let (goal, first, repeat) = prepare(args, Local::now())?;
    let active = all()?.iter().filter(|r| r.status == "active").count();
    if active >= MAX_ACTIVE {
        return Err(format!("There are already {} active scheduled tasks; pause or delete one first.", MAX_ACTIVE));
    }
    let row = add(workspace, &goal, model, repeat, first.timestamp())?;
    Ok(ScheduleResult {
        task: view(&row),
        rules: "It runs on its own while AI CoWorker is open, in this workspace. Nobody approves anything during a scheduled run: \
                anything that needs approval (delete, commands, internet, email) is declined automatically and the run stops there. \
                Each run is saved in History and ends with a notification."
            .into(),
    })
}

#[derive(Serialize, Debug)]
pub struct ListResult {
    pub now: String,
    pub tasks: Vec<TaskView>,
}

pub fn list_tasks() -> Result<ListResult, String> {
    Ok(ListResult { now: Local::now().format("%a %-d %b %Y, %H:%M").to_string(), tasks: all()?.iter().map(view).collect() })
}

/// pause / resume / delete. Used by the agent tool and by the app's buttons.
pub fn update_task(id: i64, action: &str) -> Result<TaskView, String> {
    if crate::agent::is_unattended() {
        return Err(NOT_IN_SCHEDULED_RUN.into());
    }
    let cur = all()?.into_iter().find(|r| r.id == id).ok_or_else(|| format!("There is no scheduled task #{}.", id))?;
    let row = match action.trim().to_lowercase().as_str() {
        "pause" => {
            if cur.status != "active" {
                return Err(format!("Task #{} is {}, not active.", id, cur.status));
            }
            set_status(id, "paused", None)?
        }
        "resume" => {
            if cur.status != "paused" {
                return Err(format!("Task #{} is {}, not paused.", id, cur.status));
            }
            // never "catch up": the next run is the next future time
            let now = Local::now();
            let due = Local.timestamp_opt(cur.next_unix, 0).single().unwrap_or(now);
            let next = if due > now { Some(due) } else { next_occurrence(due, &cur.repeat, now) };
            match next {
                Some(n) => set_status(id, "active", Some(n.timestamp()))?,
                None => return Err(format!("Task #{} was a one-time task and its time has passed; schedule it again.", id)),
            }
        }
        "delete" => set_status(id, "deleted", None)?,
        other => return Err(format!("Unknown action '{}': use pause, resume or delete.", other)),
    };
    Ok(view(&row))
}

pub fn update_task_args(args: &Value) -> Result<TaskView, String> {
    let id = args
        .get("id")
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().trim_start_matches('#').parse().ok())))
        .ok_or("Give the task's id (see list_scheduled_tasks).")?;
    update_task(id, args.get("action").and_then(|v| v.as_str()).unwrap_or(""))
}

// ---------------------------------------------------------------
// the scheduler
// ---------------------------------------------------------------

/// How a scheduled run ended (filled in by lib.rs, which owns the agent).
#[derive(Debug, Clone)]
pub struct RunReport {
    /// done | needed_approval | stopped | error
    pub status: String,
    pub summary: String,
    pub run_id: Option<i64>,
}

pub type Runner = Arc<dyn Fn(&ScheduleRow) -> RunReport + Send + Sync>;
pub type Notifier = Arc<dyn Fn(&str, &str) + Send + Sync>;

fn short(s: &str, n: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > n { format!("{}…", one.chars().take(n).collect::<String>()) } else { one }
}

/// Runs (or skips) every due task, one after another. Testable: the runner
/// and the notifier are passed in.
pub fn tick(now: DateTime<Local>, run: &Runner, notify: &Notifier) -> usize {
    let Ok(rows) = all() else { return 0 };
    let mut handled = 0;
    for r in rows.into_iter().filter(|r| r.status == "active" && r.next_unix <= now.timestamp()) {
        handled += 1;
        let due = Local.timestamp_opt(r.next_unix, 0).single().unwrap_or(now);
        let next = next_occurrence(due, &r.repeat, now).map(|d| d.timestamp());
        if now.timestamp() - r.next_unix > MISSED_GRACE_SECS {
            let _ = after_run(r.id, now.timestamp(), "missed", None, next);
            notify(
                "⏭️ Scheduled task skipped",
                &format!("“{}” was due {} while AI CoWorker was closed.{}", short(&r.goal, 80), fmt_local(r.next_unix), next.map(|n| format!(" Next: {}", fmt_local(n))).unwrap_or_default()),
            );
            continue;
        }
        // book the next time BEFORE running, so a crash mid-run can't make it run again and again
        let booked = match next {
            Some(n) => set_status(r.id, "active", Some(n)),
            None => set_status(r.id, "done", None),
        };
        if booked.is_err() {
            continue;
        }
        let report = run(&r);
        let _ = after_run(r.id, now.timestamp(), &report.status, report.run_id, next);
        let (title, body) = match report.status.as_str() {
            "done" => ("✅ Scheduled task done", short(&report.summary, 220)),
            "needed_approval" => ("⏸️ Scheduled task stopped", format!("It needed your approval ({}), which can't be given while you're away. Open History to finish it.", short(&report.summary, 120))),
            _ => ("⚠️ Scheduled task failed", short(&report.summary, 200)),
        };
        notify(title, &format!("“{}”\n{}", short(&r.goal, 70), body));
    }
    handled
}

pub fn start_scheduler(run: Runner, notify: Notifier) {
    std::thread::Builder::new()
        .name("scheduled-tasks".into())
        .spawn(move || {
            // give the app a moment to start before the first check
            std::thread::sleep(std::time::Duration::from_secs(20));
            loop {
                tick(Local::now(), &run, &notify);
                std::thread::sleep(std::time::Duration::from_secs(TICK_SECS));
            }
        })
        .ok();
}

// ---------------------------------------------------------------
// Tests: `cargo test schedules`
// ---------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        local_from_naive(chrono::NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, 0).unwrap()).unwrap()
    }

    #[test]
    fn schedules_first_run_times() {
        let sat_evening = at(2026, 12, 5, 18, 10);
        assert_eq!(first_run("08:00", "daily", sat_evening).unwrap(), at(2026, 12, 6, 8, 0), "bare time = next time the clock shows it");
        assert_eq!(first_run("at 9pm", "none", sat_evening).unwrap(), at(2026, 12, 5, 21, 0));
        assert_eq!(first_run("08:00", "weekdays", sat_evening).unwrap(), at(2026, 12, 7, 8, 0), "weekdays skip Sat/Sun");
        assert_eq!(first_run("tomorrow 7:30", "none", sat_evening).unwrap(), at(2026, 12, 6, 7, 30));
        assert_eq!(first_run("2026-12-09T10:00", "weekly", sat_evening).unwrap(), at(2026, 12, 9, 10, 0));
        assert!(first_run("2026-12-05T09:00", "none", sat_evening).unwrap_err().contains("passed"));
        let (g, _, r) = prepare(&json!({"goal":"Summarise the .txt files in inbox/ into today.md","when":"08:00","repeat":"weekdays"}), sat_evening).unwrap();
        assert_eq!((g.as_str(), r), ("Summarise the .txt files in inbox/ into today.md", "weekdays"));
        assert!(prepare(&json!({"goal":"hi","when":"08:00"}), sat_evening).is_err());
        assert!(prepare(&json!({"goal":"Summarise inbox","when":"08:00","repeat":"hourly"}), sat_evening).is_err());
        assert!(prepare(&json!({"goal":"Summarise inbox"}), sat_evening).is_err());
    }

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn schedules_unattended_runs_only_change_files_the_goal_names() {
        use crate::agent::dispatch::unattended_scope_check as check;
        let dir = std::env::temp_dir().join(format!("aicw_scope_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("archive")).unwrap();
        std::fs::write(dir.join("today.md"), "old").unwrap();
        std::fs::write(dir.join("archive/grades.txt"), "keep").unwrap();
        let ws = dir.to_str().unwrap();
        let w = |p: &str| json!({ "relative_path": p, "content": "" });
        // outside a scheduled run: no extra rule
        assert!(check(ws, "write_file", &w("archive/grades.txt")).is_ok());
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let goal = "Summarise the .txt files in inbox/ into today.md".to_string();
        let r = rt.block_on(crate::agent::UNATTENDED.scope(true, crate::agent::SCHEDULED_GOAL.scope(goal, async {
            (
                check(ws, "write_file", &w("today.md")),
                check(ws, "write_file", &w("archive/grades.txt")),
                check(ws, "write_file", &w("new-summary.md")),
                check(ws, "move_rename", &json!({ "from_relative_path": "archive/grades.txt", "to_relative_path": "x.txt" })),
                check(ws, "organize_files", &json!({ "relative_path": ".", "by": "type" })),
                check(ws, "organize_files", &json!({ "relative_path": ".", "by": "type", "dry_run": true })),
                check(ws, "read_file", &json!({ "relative_path": "archive/grades.txt" })),
            )
        })));
        assert!(r.0.is_ok(), "the goal names today.md");
        assert!(r.1.unwrap_err().starts_with("PRIVILEGED_CONFIRMATION_REQUIRED"), "not named in the goal");
        assert!(r.2.is_ok(), "new files are fine");
        assert!(r.3.is_err() && r.4.is_err(), "moving / organising existing things");
        assert!(r.5.is_ok() && r.6.is_ok(), "previews and reading are fine");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schedules_tick_runs_due_tasks_once_skips_old_ones_and_blocks_self_scheduling() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = std::env::temp_dir().join(format!("aicw_sch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("AICOWORKER_SCHEDULES_MOCK", dir.join("schedules.json"));
        let now = Local::now();
        let daily = add("ws", "summarise inbox into today.md", "m", "daily", now.timestamp() - 60).unwrap();
        let once = add("ws", "tidy the downloads folder", "m", "none", now.timestamp() - 30).unwrap();
        let old = add("ws", "weekly report", "m", "weekly", now.timestamp() - 5 * 3600).unwrap();
        let later = add("ws", "later thing", "m", "none", now.timestamp() + 3600).unwrap();

        let ran: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(vec![]));
        let shown: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let (r2, s2) = (ran.clone(), shown.clone());
        let runner: Runner = Arc::new(move |t| {
            r2.lock().unwrap().push(t.id);
            if t.id == 2 {
                RunReport { status: "needed_approval".into(), summary: "delete_file".into(), run_id: Some(42) }
            } else {
                RunReport { status: "done".into(), summary: "Wrote today.md".into(), run_id: Some(41) }
            }
        });
        let notifier: Notifier = Arc::new(move |t, b| s2.lock().unwrap().push(format!("{} | {}", t, b)));
        assert_eq!(tick(now, &runner, &notifier), 3);
        assert_eq!(*ran.lock().unwrap(), vec![daily.id, once.id], "the 5-hours-late one is skipped, not run");
        assert_eq!(tick(now, &runner, &notifier), 0, "nothing runs twice");
        let rows = all().unwrap();
        let get = |id: i64| rows.iter().find(|r| r.id == id).unwrap().clone();
        assert!(get(daily.id).status == "active" && get(daily.id).next_unix > now.timestamp() && get(daily.id).last_run_id == Some(41));
        assert_eq!((get(once.id).status.as_str(), get(once.id).last_status.as_deref()), ("done", Some("needed_approval")));
        assert_eq!((get(old.id).last_status.as_deref(), get(old.id).run_count), (Some("missed"), 0));
        assert_eq!(get(later.id).last_status, None);
        let s = shown.lock().unwrap().join("\n");
        assert!(s.contains("✅ Scheduled task done") && s.contains("⏸️ Scheduled task stopped") && s.contains("⏭️ Scheduled task skipped"), "{}", s);

        // pause / resume / delete; resume never catches up
        update_task(daily.id, "pause").unwrap();
        assert!(update_task(daily.id, "pause").is_err());
        let v = update_task(daily.id, "resume").unwrap();
        assert_eq!(v.status, "active");
        update_task(later.id, "delete").unwrap();
        assert!(all().unwrap().iter().all(|r| r.id != later.id));

        // inside a scheduled run nothing can be scheduled or changed
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (a, b) = rt.block_on(crate::agent::UNATTENDED.scope(true, async {
            (
                schedule_task("ws", "m", &json!({"goal":"copy myself every hour","when":"08:00","repeat":"daily"})).map(|_| ()),
                update_task(daily.id, "delete").map(|_| ()),
            )
        }));
        assert!(a.unwrap_err().contains("inside a scheduled run") && b.unwrap_err().contains("inside a scheduled run"));
        assert!(schedule_task("ws", "m", &json!({"goal":"Summarise inbox into today.md","when":"08:00","repeat":"daily"})).is_ok(), "outside: fine");
        std::env::remove_var("AICOWORKER_SCHEDULES_MOCK");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

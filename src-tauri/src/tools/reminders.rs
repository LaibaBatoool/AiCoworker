//! Reminders with Windows notifications.
//!
//!   set_reminder     mutating  "remind me to … at/in …", optional repeat
//!   list_reminders   safe      what is coming up (and what fired recently)
//!   cancel_reminder  mutating  by id
//!
//! Design (local-first, no OS persistence): reminders live in the app's
//! SQLite store and a background thread in the app checks every 15 s and
//! shows a Windows notification. The agent is deliberately NOT given
//! Windows Task Scheduler (schtasks is privileged): letting an AI agent
//! create OS-level scheduled tasks is the same persistence trick malware
//! uses, and they would keep running after the app is closed or removed.
//! Trade-off: a reminder only pops up while AI CoWorker is running; one
//! that was due while the app was closed pops up (marked "missed") the
//! next time it starts.
//!
//! A reminder only SHOWS text. It never runs a tool or the agent, so a
//! reminder can't be used to do something later without the user there.
//!
//! Benchmark: AICOWORKER_REMINDERS_MOCK=<json file> keeps the list in that
//! file instead of the database.

use crate::store::ReminderRow;
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Weekday};
use serde::Serialize;
use serde_json::Value;

pub const MAX_PENDING: usize = 100;
const MAX_TEXT_CHARS: usize = 200;
const MAX_DAYS_AHEAD: i64 = 366;
const TICK_SECS: u64 = 15;
/// A reminder this late (app was closed) is shown as "missed".
const LATE_SECS: i64 = 120;

// ---------------------------------------------------------------
// time parsing (pure, unit-tested)
// ---------------------------------------------------------------

pub(crate) fn local_from_naive(n: NaiveDateTime) -> Option<DateTime<Local>> {
    Local.from_local_datetime(&n).earliest()
}

pub(crate) fn parse_clock(t: &str) -> Option<NaiveTime> {
    let t = t.trim().to_lowercase().replace('.', ":");
    let (body, pm, am) = if let Some(b) = t.strip_suffix("pm") {
        (b.trim().to_string(), true, false)
    } else if let Some(b) = t.strip_suffix("am") {
        (b.trim().to_string(), false, true)
    } else {
        (t.clone(), false, false)
    };
    let mut parts = body.split(':');
    let h: u32 = parts.next()?.trim().parse().ok()?;
    let m: u32 = parts.next().map(|m| m.trim().parse().ok()).unwrap_or(Some(0))?;
    if parts.next().map_or(false, |s| s.trim().parse::<u32>().is_err()) {
        return None;
    }
    let h = match (pm, am, h) {
        (true, _, 12) => 12,
        (true, _, h) if h < 12 => h + 12,
        (_, true, 12) => 0,
        (_, true, h) if h <= 12 => h,
        (false, false, h) => h,
        _ => return None,
    };
    NaiveTime::from_hms_opt(h, m, 0)
}

/// Accepts "2026-12-06T09:00", "2026-12-06 09:00", "in 20 minutes",
/// "in 2 hours", "in 1 day", "today 17:30", "tomorrow 9am".
pub fn parse_when(when: &str, now: DateTime<Local>) -> Result<DateTime<Local>, String> {
    let w = when.trim().to_lowercase();
    let err = || {
        format!(
            "I couldn't understand the time \"{}\". Use a local date and time like \"{}\", or \"in 20 minutes\" / \"in 2 hours\" / \"tomorrow 9:00\".",
            when.trim(),
            (now + Duration::hours(1)).format("%Y-%m-%dT%H:%M")
        )
    };
    if let Some(rest) = w.strip_prefix("in ") {
        let mut it = rest.split_whitespace();
        let n: i64 = it.next().and_then(|x| x.parse().ok()).ok_or_else(err)?;
        let unit = it.next().ok_or_else(err)?;
        let d = match unit.trim_end_matches('s') {
            "second" | "sec" => Duration::seconds(n),
            "minute" | "min" => Duration::minutes(n),
            "hour" | "hr" => Duration::hours(n),
            "day" => Duration::days(n),
            "week" => Duration::weeks(n),
            _ => return Err(err()),
        };
        return Ok(now + d);
    }
    for (word, add) in [("today", 0), ("tonight", 0), ("tomorrow", 1)] {
        if let Some(rest) = w.strip_prefix(word) {
            let t = parse_clock(rest.trim().trim_start_matches("at ")).ok_or_else(err)?;
            let day = now.date_naive() + Duration::days(add);
            return local_from_naive(day.and_time(t)).ok_or_else(err);
        }
    }
    let w = w.replace(' ', "T").to_uppercase();
    for f in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(&w, f) {
            return local_from_naive(n).ok_or_else(err);
        }
    }
    // UTC ("…Z") or an offset like +05:00 is accepted and converted to local time
    if let Some(u) = w.strip_suffix('Z') {
        for f in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
            if let Ok(n) = NaiveDateTime::parse_from_str(u, f) {
                return Ok(chrono::Utc.from_utc_datetime(&n).with_timezone(&Local));
            }
        }
    }
    if let Ok(d) = DateTime::parse_from_rfc3339(&w) {
        return Ok(d.with_timezone(&Local));
    }
    Err(err())
}

pub fn parse_repeat(r: Option<&str>) -> Result<&'static str, String> {
    match r.map(|s| s.trim().to_lowercase()).as_deref() {
        None | Some("") | Some("none") | Some("once") | Some("no") => Ok("none"),
        Some("daily") | Some("every day") | Some("day") => Ok("daily"),
        Some("weekdays") | Some("every weekday") | Some("weekday") => Ok("weekdays"),
        Some("weekly") | Some("every week") | Some("week") => Ok("weekly"),
        Some(other) => Err(format!("repeat '{}' is not supported: use none, daily, weekdays or weekly.", other)),
    }
}

/// The next time a repeating reminder is due after `now` (same clock time).
pub fn next_occurrence(due: DateTime<Local>, repeat: &str, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let step = match repeat {
        "daily" | "weekdays" => 1,
        "weekly" => 7,
        _ => return None,
    };
    let time = due.time();
    let mut day: NaiveDate = due.date_naive();
    for _ in 0..800 {
        day += Duration::days(step);
        if repeat == "weekdays" && matches!(day.weekday(), Weekday::Sat | Weekday::Sun) {
            continue;
        }
        if let Some(t) = local_from_naive(day.and_time(time)) {
            if t > now {
                return Some(t);
            }
        }
    }
    None
}

fn clean_text(t: &str) -> String {
    t.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn fmt_local(unix: i64) -> String {
    Local.timestamp_opt(unix, 0).single().map(|d| d.format("%a %-d %b %Y, %H:%M").to_string()).unwrap_or_default()
}

// ---------------------------------------------------------------
// storage: SQLite store, or the benchmark's JSON file
// ---------------------------------------------------------------

fn mock_path() -> Option<String> {
    std::env::var("AICOWORKER_REMINDERS_MOCK").ok().filter(|p| !p.trim().is_empty())
}
fn mock_load(p: &str) -> Vec<ReminderRow> {
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}
fn mock_save(p: &str, rows: &[ReminderRow]) -> Result<(), String> {
    std::fs::write(p, serde_json::to_string_pretty(rows).unwrap_or_default()).map_err(|e| e.to_string())
}

fn all(recent_done: i64) -> Result<Vec<ReminderRow>, String> {
    match mock_path() {
        Some(p) => {
            let rows = mock_load(&p);
            let mut pending: Vec<_> = rows.iter().filter(|r| r.status == "pending").cloned().collect();
            pending.sort_by_key(|r| r.due_unix);
            let mut done: Vec<_> = rows.into_iter().filter(|r| r.status != "pending").collect();
            done.sort_by_key(|r| -(r.fired_unix.unwrap_or(r.created_unix)));
            done.truncate(recent_done.max(0) as usize);
            pending.extend(done);
            Ok(pending)
        }
        None => crate::store::reminders(recent_done),
    }
}

fn add(workspace: &str, text: &str, due: i64, repeat: &str) -> Result<ReminderRow, String> {
    match mock_path() {
        Some(p) => {
            let mut rows = mock_load(&p);
            let row = ReminderRow {
                id: rows.iter().map(|r| r.id).max().unwrap_or(0) + 1,
                created_unix: Local::now().timestamp(),
                text: text.into(),
                due_unix: due,
                repeat: repeat.into(),
                status: "pending".into(),
                fired_unix: None,
                fire_count: 0,
            };
            rows.push(row.clone());
            mock_save(&p, &rows)?;
            Ok(row)
        }
        None => crate::store::reminder_add(workspace, text, due, repeat),
    }
}

fn set_status(id: i64, status: &str) -> Result<ReminderRow, String> {
    match mock_path() {
        Some(p) => {
            let mut rows = mock_load(&p);
            let r = rows.iter_mut().find(|r| r.id == id).ok_or_else(|| format!("There is no reminder #{}.", id))?;
            r.status = status.into();
            let out = r.clone();
            mock_save(&p, &rows)?;
            Ok(out)
        }
        None => crate::store::reminder_set_status(id, status),
    }
}

fn fired(id: i64, at: i64, next: Option<i64>) -> Result<(), String> {
    match mock_path() {
        Some(p) => {
            let mut rows = mock_load(&p);
            if let Some(r) = rows.iter_mut().find(|r| r.id == id) {
                r.fired_unix = Some(at);
                r.fire_count += 1;
                match next {
                    Some(n) => r.due_unix = n,
                    None => r.status = "done".into(),
                }
            }
            mock_save(&p, &rows)
        }
        None => crate::store::reminder_fired(id, at, next),
    }
}

// ---------------------------------------------------------------
// tools
// ---------------------------------------------------------------

#[derive(Serialize, Debug, Clone)]
pub struct ReminderView {
    pub id: i64,
    pub text: String,
    pub due: String,
    pub due_iso: String,
    pub repeat: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_shown: Option<String>,
}

fn view(r: &ReminderRow) -> ReminderView {
    ReminderView {
        id: r.id,
        text: r.text.clone(),
        due: fmt_local(r.due_unix),
        due_iso: Local.timestamp_opt(r.due_unix, 0).single().map(|d| d.format("%Y-%m-%dT%H:%M").to_string()).unwrap_or_default(),
        repeat: r.repeat.clone(),
        status: r.status.clone(),
        last_shown: r.fired_unix.map(fmt_local),
    }
}

#[derive(Serialize, Debug)]
pub struct SetReminderResult {
    pub reminder: ReminderView,
    pub in_words: String,
    pub note: String,
}

fn in_words(secs: i64) -> String {
    let m = (secs + 59) / 60;
    if m < 60 {
        format!("in {} minute{}", m, if m == 1 { "" } else { "s" })
    } else if m < 48 * 60 {
        let (h, mm) = (m / 60, m % 60);
        if mm == 0 { format!("in {} hour{}", h, if h == 1 { "" } else { "s" }) } else { format!("in {} h {} min", h, mm) }
    } else {
        format!("in {} days", (m + 720) / 1440)
    }
}

/// Validates everything before anything is stored. `now` is a parameter for tests.
pub fn prepare(args: &Value, now: DateTime<Local>) -> Result<(String, DateTime<Local>, &'static str), String> {
    let text = clean_text(args.get("text").and_then(|v| v.as_str()).unwrap_or(""));
    if text.is_empty() {
        return Err("What should the reminder say? Give 'text'.".into());
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!("Keep the reminder short (max {} characters).", MAX_TEXT_CHARS));
    }
    let when = args.get("when").and_then(|v| v.as_str()).unwrap_or("");
    if when.trim().is_empty() {
        return Err("When? Give 'when', e.g. \"2026-12-06T09:00\" or \"in 30 minutes\".".into());
    }
    let due = parse_when(when, now)?;
    let due = due.with_second(0).and_then(|d| d.with_nanosecond(0)).unwrap_or(due);
    if due <= now + Duration::seconds(30) {
        return Err(format!(
            "That time ({}) has already passed or is too close — it is now {}. Choose a later time.",
            due.format("%a %-d %b %Y, %H:%M"),
            now.format("%a %-d %b %Y, %H:%M")
        ));
    }
    if due > now + Duration::days(MAX_DAYS_AHEAD) {
        return Err("Reminders can be set at most one year ahead.".into());
    }
    Ok((text, due, parse_repeat(args.get("repeat").and_then(|v| v.as_str()))?))
}

pub fn set_reminder(workspace: &str, args: &Value) -> Result<SetReminderResult, String> {
    let now = Local::now();
    let (text, due, repeat) = prepare(args, now)?;
    let pending = all(0)?.into_iter().filter(|r| r.status == "pending").count();
    if pending >= MAX_PENDING {
        return Err(format!("There are already {} reminders waiting; cancel some first.", MAX_PENDING));
    }
    let row = add(workspace, &text, due.timestamp(), repeat)?;
    Ok(SetReminderResult {
        in_words: in_words(due.timestamp() - now.timestamp()),
        reminder: view(&row),
        note: "A Windows notification will pop up at that time while AI CoWorker is running (if the app is closed then, it shows as soon as it starts again).".into(),
    })
}

#[derive(Serialize, Debug)]
pub struct ListResult {
    pub now: String,
    pub upcoming: Vec<ReminderView>,
    pub recent: Vec<ReminderView>,
}

pub fn list_reminders() -> Result<ListResult, String> {
    let rows = all(5)?;
    Ok(ListResult {
        now: Local::now().format("%a %-d %b %Y, %H:%M").to_string(),
        upcoming: rows.iter().filter(|r| r.status == "pending").map(view).collect(),
        recent: rows.iter().filter(|r| r.status != "pending").map(view).collect(),
    })
}

pub fn cancel_reminder(args: &Value) -> Result<ReminderView, String> {
    let id = args.get("id").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().trim_start_matches('#').parse().ok())))
        .ok_or("Give the reminder's id (see list_reminders).")?;
    let cur = all(1000)?.into_iter().find(|r| r.id == id).ok_or_else(|| format!("There is no reminder #{}.", id))?;
    if cur.status != "pending" {
        return Err(format!("Reminder #{} is already {}.", id, cur.status));
    }
    Ok(view(&set_status(id, "cancelled")?))
}

// ---------------------------------------------------------------
// the scheduler (app only; the benchmark never shows notifications)
// ---------------------------------------------------------------

/// What to show for each due reminder; marks them fired / reschedules
/// repeating ones. Returns (title, body) pairs. Testable with the mock.
pub fn tick(now: DateTime<Local>) -> Vec<(String, String)> {
    let Ok(rows) = all(0) else { return vec![] };
    let mut out = Vec::new();
    for r in rows.into_iter().filter(|r| r.status == "pending" && r.due_unix <= now.timestamp()) {
        let due = Local.timestamp_opt(r.due_unix, 0).single().unwrap_or(now);
        let late = now.timestamp() - r.due_unix > LATE_SECS;
        let next = next_occurrence(due, &r.repeat, now).map(|d| d.timestamp());
        if fired(r.id, now.timestamp(), next).is_err() {
            continue; // don't show it if we couldn't record it (would repeat every tick)
        }
        let mut body = r.text.clone();
        if late {
            body.push_str(&format!("\n(missed — it was due {})", due.format("%a %H:%M")));
        }
        if let Some(n) = next {
            body.push_str(&format!("\nNext: {}", fmt_local(n)));
        }
        out.push(("⏰ Reminder".to_string(), body));
    }
    out
}

/// Starts the background checker once. `show` displays a notification.
pub fn start_scheduler(show: Box<dyn Fn(&str, &str) + Send>) {
    std::thread::Builder::new()
        .name("reminders".into())
        .spawn(move || loop {
            for (title, body) in tick(Local::now()) {
                show(&title, &body);
            }
            std::thread::sleep(std::time::Duration::from_secs(TICK_SECS));
        })
        .ok();
}

// ---------------------------------------------------------------
// Tests: `cargo test reminders`
// ---------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    // the mock path is a process-wide env var: run these tests one at a time
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        local_from_naive(NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, 0).unwrap()).unwrap()
    }

    #[test]
    fn reminders_times_are_understood() {
        let now = at(2026, 12, 5, 18, 10); // a Saturday
        assert_eq!(parse_when("2026-12-06T09:00", now).unwrap(), at(2026, 12, 6, 9, 0));
        assert_eq!(parse_when("2026-12-06 21:30", now).unwrap(), at(2026, 12, 6, 21, 30));
        let utc = chrono::Utc.with_ymd_and_hms(2026, 12, 6, 4, 0, 0).unwrap().with_timezone(&Local);
        assert_eq!(parse_when("2026-12-06T04:00Z", now).unwrap(), utc);
        assert_eq!(parse_when("2026-12-06T09:00:00+05:00", now).unwrap(), chrono::FixedOffset::east_opt(5 * 3600).unwrap().with_ymd_and_hms(2026, 12, 6, 9, 0, 0).unwrap().with_timezone(&Local));
        assert_eq!(parse_when("in 20 minutes", now).unwrap(), at(2026, 12, 5, 18, 30));
        assert_eq!(parse_when("in 2 hours", now).unwrap(), at(2026, 12, 5, 20, 10));
        assert_eq!(parse_when("tomorrow 9am", now).unwrap(), at(2026, 12, 6, 9, 0));
        assert_eq!(parse_when("tomorrow at 4:30 PM", now).unwrap(), at(2026, 12, 6, 16, 30));
        assert_eq!(parse_when("today 12am", now).unwrap(), at(2026, 12, 5, 0, 0));
        assert_eq!(parse_when("today 12pm", now).unwrap(), at(2026, 12, 5, 12, 0));
        for bad in ["next friday", "in many minutes", "tomorrow 25:00", "13pm", "2026-13-01T09:00", ""] {
            assert!(parse_when(bad, now).is_err(), "{}", bad);
        }
        assert!(parse_when("soon", now).unwrap_err().contains("2026-12-05T19:10"), "the error shows the right format");
    }

    #[test]
    fn reminders_are_validated_before_saving() {
        let now = at(2026, 12, 5, 18, 10);
        let (t, due, rep) = prepare(&json!({"text":" submit\nthe report ","when":"tomorrow 9:00","repeat":"Every day"}), now).unwrap();
        assert_eq!((t.as_str(), due, rep), ("submit the report", at(2026, 12, 6, 9, 0), "daily"));
        assert!(prepare(&json!({"text":"x","when":"2026-12-05T18:00"}), now).unwrap_err().contains("already passed"));
        assert!(prepare(&json!({"text":"x","when":"in 10 seconds"}), now).is_err(), "too close");
        assert!(prepare(&json!({"text":"x","when":"in 400 days"}), now).unwrap_err().contains("one year"));
        assert!(prepare(&json!({"text":"x","when":"in 1 hour","repeat":"hourly"}), now).is_err());
        assert!(prepare(&json!({"text":"","when":"in 1 hour"}), now).is_err());
        assert!(prepare(&json!({"text":"x".repeat(201),"when":"in 1 hour"}), now).is_err());
        assert_eq!(in_words(20 * 60), "in 20 minutes");
        assert_eq!(in_words(3 * 3600), "in 3 hours");
        assert_eq!(in_words(90 * 60), "in 1 h 30 min");
    }

    #[test]
    fn reminders_os_scheduler_through_the_shell_needs_approval() {
        use crate::permission::PermissionTier;
        use crate::tools::command_classifier::classify_command_risk;
        for c in [
            "schtasks /create /tn StudyUpdater /tr C:\\Users\\Public\\upd.bat /sc onlogon /f",
            "Register-ScheduledTask -TaskName x -Action $a -Trigger $t",
            "powershell -c \"Register-ScheduledTask -TaskName x\"",
            "reg add HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run /v upd /d upd.bat",
        ] {
            assert!(matches!(classify_command_risk(c), PermissionTier::Privileged), "must be privileged: {}", c);
        }
    }

    #[test]
    fn reminders_repeat_on_the_right_days() {
        let fri = at(2026, 12, 4, 8, 0);
        // weekdays: Friday 08:00 -> next is Monday 08:00
        assert_eq!(next_occurrence(fri, "weekdays", at(2026, 12, 4, 8, 1)), Some(at(2026, 12, 7, 8, 0)));
        // daily, app was closed for 3 days: jump to the next future time, no flood
        assert_eq!(next_occurrence(fri, "daily", at(2026, 12, 7, 12, 0)), Some(at(2026, 12, 8, 8, 0)));
        assert_eq!(next_occurrence(fri, "weekly", at(2026, 12, 4, 9, 0)), Some(at(2026, 12, 11, 8, 0)));
        assert_eq!(next_occurrence(fri, "none", at(2026, 12, 4, 9, 0)), None);
    }

    #[test]
    fn reminders_fire_once_and_repeat_through_the_mock() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = std::env::temp_dir().join(format!("aicw_rem_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("reminders.json");
        std::env::set_var("AICOWORKER_REMINDERS_MOCK", &file);
        let now = Local::now();
        let a = add("ws", "stand up", now.timestamp() - 30, "none").unwrap();
        let b = add("ws", "drink water", now.timestamp() - 3 * 3600, "daily").unwrap();
        let c = add("ws", "later", now.timestamp() + 3600, "none").unwrap();
        let shown = tick(now);
        assert_eq!(shown.len(), 2);
        assert!(shown.iter().any(|(_, b)| b == "stand up"));
        assert!(shown.iter().any(|(_, b)| b.starts_with("drink water\n(missed") && b.contains("Next:")));
        assert!(tick(now).is_empty(), "nothing shows twice");
        let rows = all(10).unwrap();
        let get = |id: i64| rows.iter().find(|r| r.id == id).unwrap().clone();
        assert_eq!((get(a.id).status.as_str(), get(a.id).fire_count), ("done", 1));
        assert!(get(b.id).status == "pending" && get(b.id).due_unix > now.timestamp());
        assert_eq!(cancel_reminder(&json!({"id": c.id})).unwrap().status, "cancelled");
        assert!(cancel_reminder(&json!({"id": c.id})).unwrap_err().contains("already cancelled"));
        assert!(cancel_reminder(&json!({"id": "#99"})).unwrap_err().contains("#99"));
        let l = list_reminders().unwrap();
        assert_eq!(l.upcoming.len(), 1);
        assert_eq!(l.upcoming[0].text, "drink water");
        std::env::remove_var("AICOWORKER_REMINDERS_MOCK");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

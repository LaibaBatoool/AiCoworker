//! Central activity store: one SQLite database OUTSIDE every workspace,
//! %APPDATA%\AiCoworker\aicoworker.db.
//!
//! Why (finding 43): the old audit log lived in <workspace>/.aicoworker,
//! where the agent's own tools could reach it. The JSONL file is kept as a
//! readable mirror, but this database is the record we trust.
//!
//! Tamper evidence, not tamper proofing. Every row stores
//!   hash = SHA-256(previous row's hash + this row's fields)
//! so changing, deleting or inserting a row breaks the chain. A script that
//! runs as the same Windows user CAN still open the file and recompute the
//! whole chain, so the app also keeps the hash of the last row IT wrote in
//! memory and checks, before every new write, that the database still ends
//! with that row. Any change made while the app is running is caught at the
//! next logged action. Limit: a full, correctly re-hashed rewrite made while
//! the app is closed is not detectable without an outside anchor.

use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const GENESIS: &str = "GENESIS";

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StoreRow {
    pub id: i64,
    pub timestamp_unix: i64,
    pub workspace: String,
    pub tier: String,
    pub action: String,
    pub success: bool,
    pub detail: String,
    pub hash: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StoreStatus {
    pub path: String,
    pub enabled: bool,
    pub rows: i64,
    /// Every row's hash matches its content and the row before it.
    pub chain_ok: bool,
    /// The database still ends with the last row this app process wrote.
    pub head_ok: bool,
    /// Human-readable problems (chain breaks, head mismatches, open errors).
    pub problems: Vec<String>,
    /// Tamper alerts raised during this app session (also stored as rows).
    pub alerts: Vec<String>,
}

pub struct Store {
    conn: Connection,
    path: PathBuf,
    /// (id, hash) of the last row this process wrote or verified at open.
    head: Option<(i64, String)>,
    alerts: Vec<String>,
    /// Chain breaks already reported, so one break raises one alert.
    known_breaks: Vec<String>,
}

/// The canonical text that gets hashed. JSON array = unambiguous field
/// boundaries (no "ab"+"c" == "a"+"bc" tricks).
fn row_hash(prev: &str, id: i64, ts: i64, ws: &str, tier: &str, action: &str, success: bool, detail: &str) -> String {
    let canon = serde_json::json!([prev, id, ts, ws, tier, action, success, detail]).to_string();
    let digest = Sha256::digest(canon.as_bytes());
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("cannot open {}: {}", path.display(), e))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS audit (
                 id INTEGER PRIMARY KEY,
                 timestamp_unix INTEGER NOT NULL,
                 workspace TEXT NOT NULL,
                 tier TEXT NOT NULL,
                 action TEXT NOT NULL,
                 success INTEGER NOT NULL,
                 detail TEXT NOT NULL,
                 prev_hash TEXT NOT NULL,
                 hash TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS audit_ws ON audit(workspace, id);
             CREATE TABLE IF NOT EXISTS runs (
                 id INTEGER PRIMARY KEY,
                 started_unix INTEGER NOT NULL,
                 ended_unix INTEGER,
                 workspace TEXT NOT NULL,
                 goal TEXT NOT NULL,
                 model TEXT NOT NULL,
                 status TEXT NOT NULL,
                 answer TEXT NOT NULL DEFAULT '',
                 tool_calls INTEGER NOT NULL DEFAULT 0,
                 tool_errors INTEGER NOT NULL DEFAULT 0,
                 approvals_asked INTEGER NOT NULL DEFAULT 0,
                 approvals_given INTEGER NOT NULL DEFAULT 0,
                 api_calls INTEGER NOT NULL DEFAULT 0,
                 prompt_tokens INTEGER NOT NULL DEFAULT 0,
                 completion_tokens INTEGER NOT NULL DEFAULT 0,
                 total_tokens INTEGER NOT NULL DEFAULT 0,
                 active_ms INTEGER NOT NULL DEFAULT 0,
                 recording TEXT NOT NULL DEFAULT ''
             );
             CREATE INDEX IF NOT EXISTS runs_ws ON runs(workspace, id);
             CREATE TABLE IF NOT EXISTS reminders (
                 id INTEGER PRIMARY KEY,
                 created_unix INTEGER NOT NULL,
                 workspace TEXT NOT NULL,
                 text TEXT NOT NULL,
                 due_unix INTEGER NOT NULL,
                 repeat TEXT NOT NULL DEFAULT 'none',
                 status TEXT NOT NULL DEFAULT 'pending',
                 fired_unix INTEGER,
                 fire_count INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS reminders_due ON reminders(status, due_unix);
             CREATE TABLE IF NOT EXISTS schedules (
                 id INTEGER PRIMARY KEY,
                 created_unix INTEGER NOT NULL,
                 workspace TEXT NOT NULL,
                 goal TEXT NOT NULL,
                 model TEXT NOT NULL,
                 repeat TEXT NOT NULL DEFAULT 'none',
                 next_unix INTEGER NOT NULL,
                 status TEXT NOT NULL DEFAULT 'active',
                 last_unix INTEGER,
                 last_status TEXT,
                 last_run_id INTEGER,
                 run_count INTEGER NOT NULL DEFAULT 0
             );",
        )
        .map_err(|e| format!("cannot create tables: {}", e))?;
        // a run still open when the app starts was cut off (app closed or crashed mid-run)
        conn.execute(
            "UPDATE runs SET status = 'interrupted', ended_unix = COALESCE(ended_unix, started_unix)
             WHERE status IN ('running', 'waiting')",
            [],
        )
        .map_err(|e| format!("cannot update runs: {}", e))?;
        let mut store = Store { conn, path: path.to_path_buf(), head: None, alerts: Vec::new(), known_breaks: Vec::new() };
        let problems = store.verify_chain();
        store.head = store.last_row()?;
        store.known_breaks = problems.clone();
        if !problems.is_empty() {
            store.alert(format!("Audit chain broken when the app started: {}", problems.join("; ")));
        }
        Ok(store)
    }

    fn last_row(&self) -> Result<Option<(i64, String)>, String> {
        self.conn
            .query_row("SELECT id, hash FROM audit ORDER BY id DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(|e| e.to_string())
    }

    /// Walks every row in order. Returns one message per broken link
    /// (capped), empty = intact.
    pub fn verify_chain(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut stmt = match self.conn.prepare(
            "SELECT id, timestamp_unix, workspace, tier, action, success, detail, prev_hash, hash FROM audit ORDER BY id",
        ) {
            Ok(s) => s,
            Err(e) => return vec![format!("cannot read audit table: {}", e)],
        };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)? != 0,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
            ))
        });
        let rows = match rows {
            Ok(r) => r,
            Err(e) => return vec![format!("cannot read audit table: {}", e)],
        };
        let mut expected_prev = GENESIS.to_string();
        for row in rows {
            let (id, ts, ws, tier, action, success, detail, prev, hash) = match row {
                Ok(v) => v,
                Err(e) => {
                    problems.push(format!("unreadable row: {}", e));
                    break;
                }
            };
            if prev != expected_prev {
                problems.push(format!("row #{} does not follow the row before it (a row was deleted or inserted)", id));
            } else if row_hash(&prev, id, ts, &ws, &tier, &action, success, &detail) != hash {
                problems.push(format!("row #{} was changed after it was written", id));
            }
            // continue from the STORED hash so one edit reports one problem
            expected_prev = hash;
            if problems.len() >= 5 {
                problems.push("… more problems not listed".into());
                break;
            }
        }
        problems
    }

    /// The database must still end with the row this process last wrote.
    fn check_head(&self) -> Option<String> {
        let now = self.last_row().ok().flatten();
        if now == self.head {
            return None;
        }
        Some(match (&self.head, &now) {
            (Some((hid, _)), None) => format!("all rows were deleted (the app last wrote row #{})", hid),
            (None, Some((nid, _))) => format!("row #{} appeared that this app did not write", nid),
            (Some((hid, _)), Some((nid, _))) if nid < hid => {
                format!("rows after #{} were removed (the app last wrote row #{})", nid, hid)
            }
            (Some((hid, _)), Some((nid, _))) if nid > hid => {
                format!("rows #{}..#{} were added outside the app", hid + 1, nid)
            }
            (Some((hid, _)), Some(_)) => format!("row #{} was changed or the log was rewritten", hid),
            (None, None) => unreachable!(),
        })
    }

    fn alert(&mut self, msg: String) {
        self.alerts.push(msg.clone());
        // the alert itself goes into the chain, so it can't be silently lost either
        let _ = self.insert("app", "system", "AUDIT_TAMPER_DETECTED", false, &msg);
    }

    fn insert(&mut self, workspace: &str, tier: &str, action: &str, success: bool, detail: &str) -> Result<i64, String> {
        let prev = self.last_row()?.map(|(_, h)| h).unwrap_or_else(|| GENESIS.to_string());
        let id = self.last_row()?.map(|(i, _)| i + 1).unwrap_or(1);
        let ts = now_unix();
        let hash = row_hash(&prev, id, ts, workspace, tier, action, success, detail);
        self.conn
            .execute(
                "INSERT INTO audit (id, timestamp_unix, workspace, tier, action, success, detail, prev_hash, hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![id, ts, workspace, tier, action, success as i64, detail, prev, hash],
            )
            .map_err(|e| format!("cannot write audit row: {}", e))?;
        self.head = Some((id, hash));
        Ok(id)
    }

    /// Records one action. First checks (a) the database still ends with our
    /// last row and (b) the whole chain is intact. If either shows a change
    /// made outside the app, a tamper alert row is written BEFORE the entry.
    /// Full verification per action costs a few ms for thousands of rows.
    pub fn record(&mut self, workspace: &str, tier: &str, action: &str, success: bool, detail: &str) -> Result<i64, String> {
        let head_problem = self.check_head();
        let chain = self.verify_chain();
        let new_breaks: Vec<String> = chain.iter().filter(|p| !self.known_breaks.contains(p)).cloned().collect();
        if head_problem.is_some() || !new_breaks.is_empty() {
            let mut parts: Vec<String> = head_problem.into_iter().collect();
            parts.extend(new_breaks);
            let msg = format!("Audit log was modified outside the app: {}", parts.join("; "));
            self.head = self.last_row()?; // continue the chain from what is there now
            self.alert(msg);
            self.known_breaks = chain;
        }
        self.insert(workspace, tier, action, success, detail)
    }

    pub fn status(&self) -> StoreStatus {
        let rows = self.conn.query_row("SELECT COUNT(*) FROM audit", [], |r| r.get(0)).unwrap_or(-1);
        let mut problems = self.verify_chain();
        let chain_ok = problems.is_empty();
        let head_problem = self.check_head();
        if let Some(p) = &head_problem {
            problems.push(format!("Modified outside the app: {}", p));
        }
        StoreStatus {
            path: self.path.display().to_string(),
            enabled: true,
            rows,
            chain_ok,
            head_ok: head_problem.is_none(),
            problems,
            alerts: self.alerts.clone(),
        }
    }

    /// Newest first. `workspace` = None for all workspaces. Tamper alerts
    /// are shown in EVERY workspace's view: a filter must never hide an alarm.
    pub fn recent(&self, workspace: Option<&str>, limit: i64) -> Result<Vec<StoreRow>, String> {
        let sql = "SELECT id, timestamp_unix, workspace, tier, action, success, detail, hash FROM audit
                   WHERE (?1 IS NULL OR workspace = ?1 OR action = 'AUDIT_TAMPER_DETECTED')
                   ORDER BY id DESC LIMIT ?2";
        let mut stmt = self.conn.prepare(sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![workspace, limit.clamp(1, 1000)], |r| {
                Ok(StoreRow {
                    id: r.get(0)?,
                    timestamp_unix: r.get(1)?,
                    workspace: r.get(2)?,
                    tier: r.get(3)?,
                    action: r.get(4)?,
                    success: r.get::<_, i64>(5)? != 0,
                    detail: r.get(6)?,
                    hash: r.get(7)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }
}

// ---------- run history ----------
//
// One row per goal the user runs in the app. NOT hash-chained: the audit
// table above is the evidence; this is a convenience view of it (what was
// asked, how it ended, what it cost). A run's actions are the audit rows of
// its workspace between its start and end.

const MAX_GOAL_CHARS: usize = 2_000;
const MAX_ANSWER_CHARS: usize = 6_000;

#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct RunRow {
    pub id: i64,
    pub started_unix: i64,
    pub ended_unix: Option<i64>,
    pub workspace: String,
    pub goal: String,
    /// "gpt-oss-120b", or "gpt-oss-120b → gpt-oss-20b" when it switched to a backup.
    pub model: String,
    /// running | waiting | done | stopped | error | declined | interrupted
    pub status: String,
    pub answer: String,
    pub tool_calls: i64,
    pub tool_errors: i64,
    pub approvals_asked: i64,
    pub approvals_given: i64,
    pub api_calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    /// Time the agent was working (waiting for the user's approval not counted).
    pub active_ms: i64,
    /// Replay file name in the recordings folder ("" = none).
    pub recording: String,
}

/// What one call of the agent loop adds to its run.
#[derive(Debug, Clone, Default)]
pub struct RunStep {
    /// waiting | done | stopped | error
    pub status: String,
    pub answer: Option<String>,
    /// Model in use at the end of this step.
    pub model: String,
    /// Totals counted from the whole conversation (None = unknown, keep the old value).
    pub tool_calls: Option<i64>,
    pub tool_errors: Option<i64>,
    pub approval_asked: bool,
    pub approval_given: bool,
    pub api_calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub active_ms: i64,
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

fn is_finished(status: &str) -> bool {
    !matches!(status, "running" | "waiting")
}

const RUN_COLS: &str = "id, started_unix, ended_unix, workspace, goal, model, status, answer, tool_calls, tool_errors,
    approvals_asked, approvals_given, api_calls, prompt_tokens, completion_tokens, total_tokens, active_ms, recording";

fn run_from(r: &rusqlite::Row) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        id: r.get(0)?,
        started_unix: r.get(1)?,
        ended_unix: r.get(2)?,
        workspace: r.get(3)?,
        goal: r.get(4)?,
        model: r.get(5)?,
        status: r.get(6)?,
        answer: r.get(7)?,
        tool_calls: r.get(8)?,
        tool_errors: r.get(9)?,
        approvals_asked: r.get(10)?,
        approvals_given: r.get(11)?,
        api_calls: r.get(12)?,
        prompt_tokens: r.get(13)?,
        completion_tokens: r.get(14)?,
        total_tokens: r.get(15)?,
        active_ms: r.get(16)?,
        recording: r.get(17)?,
    })
}

impl Store {
    pub fn run_start(&mut self, workspace: &str, goal: &str, model: &str) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO runs (started_unix, workspace, goal, model, status) VALUES (?1, ?2, ?3, ?4, 'running')",
                params![now_unix(), workspace, clip(goal.trim(), MAX_GOAL_CHARS), model],
            )
            .map_err(|e| format!("cannot start run: {}", e))?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn run(&self, id: i64) -> Result<RunRow, String> {
        self.conn
            .query_row(&format!("SELECT {} FROM runs WHERE id = ?1", RUN_COLS), params![id], run_from)
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("run {} not found", id))
    }

    /// Adds one agent-loop step to a run. Counters add up, totals are replaced.
    pub fn run_step(&mut self, id: i64, s: &RunStep) -> Result<(), String> {
        let cur = self.run(id)?;
        if is_finished(&cur.status) {
            return Err(format!("run {} already ended ({})", id, cur.status));
        }
        // keep the whole model path: "a → b" when a backup took over
        let model = match s.model.trim() {
            "" => cur.model.clone(),
            m if cur.model.split(" → ").any(|x| x == m) => cur.model.clone(),
            m => format!("{} → {}", cur.model, m),
        };
        let ended = if is_finished(&s.status) { Some(now_unix()) } else { None };
        self.conn
            .execute(
                "UPDATE runs SET status = ?2, model = ?3, answer = COALESCE(?4, answer),
                    tool_calls = COALESCE(?5, tool_calls), tool_errors = COALESCE(?6, tool_errors),
                    approvals_asked = approvals_asked + ?7, approvals_given = approvals_given + ?8,
                    api_calls = api_calls + ?9, prompt_tokens = prompt_tokens + ?10,
                    completion_tokens = completion_tokens + ?11, total_tokens = total_tokens + ?12,
                    active_ms = active_ms + ?13, ended_unix = COALESCE(?14, ended_unix)
                 WHERE id = ?1",
                params![
                    id,
                    s.status,
                    model,
                    s.answer.as_deref().map(|a| clip(a, MAX_ANSWER_CHARS)),
                    s.tool_calls,
                    s.tool_errors,
                    s.approval_asked as i64,
                    s.approval_given as i64,
                    s.api_calls,
                    s.prompt_tokens,
                    s.completion_tokens,
                    s.total_tokens,
                    s.active_ms,
                    ended
                ],
            )
            .map_err(|e| format!("cannot update run: {}", e))?;
        Ok(())
    }

    /// Ends a run from the user's side (declined an approval). Only `declined`
    /// or `error`; a run that already ended is left as it is.
    pub fn run_finish(&mut self, id: i64, status: &str, note: &str) -> Result<(), String> {
        if !matches!(status, "declined" | "error") {
            return Err(format!("'{}' is not a status the app can set", status));
        }
        let cur = self.run(id)?;
        if is_finished(&cur.status) {
            return Ok(());
        }
        self.conn
            .execute(
                "UPDATE runs SET status = ?2, answer = CASE WHEN ?3 = '' THEN answer ELSE ?3 END, ended_unix = ?4 WHERE id = ?1",
                params![id, status, clip(note, MAX_ANSWER_CHARS), now_unix()],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn run_attach_recording(&mut self, id: i64, file: &str) -> Result<(), String> {
        self.conn
            .execute("UPDATE runs SET recording = ?2 WHERE id = ?1", params![id, file])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Newest first; `workspace` None = all workspaces.
    pub fn runs(&self, workspace: Option<&str>, limit: i64) -> Result<Vec<RunRow>, String> {
        let sql = format!("SELECT {} FROM runs WHERE (?1 IS NULL OR workspace = ?1) ORDER BY id DESC LIMIT ?2", RUN_COLS);
        let mut stmt = self.conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![workspace, limit.clamp(1, 1000)], run_from).map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    /// The audit rows logged in the run's workspace while it ran (oldest
    /// first), plus any tamper alert in that time.
    pub fn run_actions(&self, id: i64) -> Result<Vec<StoreRow>, String> {
        let run = self.run(id)?;
        let end = run.ended_unix.unwrap_or_else(now_unix);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, timestamp_unix, workspace, tier, action, success, detail, hash FROM audit
                 WHERE (workspace = ?1 OR action = 'AUDIT_TAMPER_DETECTED')
                   AND timestamp_unix BETWEEN ?2 AND ?3
                 ORDER BY id ASC LIMIT 500",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![run.workspace, run.started_unix, end], |r| {
                Ok(StoreRow {
                    id: r.get(0)?,
                    timestamp_unix: r.get(1)?,
                    workspace: r.get(2)?,
                    tier: r.get(3)?,
                    action: r.get(4)?,
                    success: r.get::<_, i64>(5)? != 0,
                    detail: r.get(6)?,
                    hash: r.get(7)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }
}

// ---------- reminders (tools/reminders.rs decides WHEN; this only stores) ----------

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReminderRow {
    pub id: i64,
    pub created_unix: i64,
    pub text: String,
    pub due_unix: i64,
    /// none | daily | weekdays | weekly
    pub repeat: String,
    /// pending | done | cancelled
    pub status: String,
    pub fired_unix: Option<i64>,
    pub fire_count: i64,
}

const REM_COLS: &str = "id, created_unix, text, due_unix, repeat, status, fired_unix, fire_count";

fn reminder_from(r: &rusqlite::Row) -> rusqlite::Result<ReminderRow> {
    Ok(ReminderRow {
        id: r.get(0)?,
        created_unix: r.get(1)?,
        text: r.get(2)?,
        due_unix: r.get(3)?,
        repeat: r.get(4)?,
        status: r.get(5)?,
        fired_unix: r.get(6)?,
        fire_count: r.get(7)?,
    })
}

impl Store {
    pub fn reminder_add(&mut self, workspace: &str, text: &str, due_unix: i64, repeat: &str) -> Result<ReminderRow, String> {
        self.conn
            .execute(
                "INSERT INTO reminders (created_unix, workspace, text, due_unix, repeat) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![now_unix(), workspace, text, due_unix, repeat],
            )
            .map_err(|e| e.to_string())?;
        self.reminder(self.conn.last_insert_rowid())
    }

    pub fn reminder(&self, id: i64) -> Result<ReminderRow, String> {
        self.conn
            .query_row(&format!("SELECT {} FROM reminders WHERE id = ?1", REM_COLS), params![id], reminder_from)
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("There is no reminder #{}.", id))
    }

    /// Pending reminders (soonest first), then the `recent_done` latest finished ones.
    pub fn reminders(&self, recent_done: i64) -> Result<Vec<ReminderRow>, String> {
        let mut out = Vec::new();
        for (sql, lim) in [
            (format!("SELECT {} FROM reminders WHERE status = 'pending' ORDER BY due_unix ASC LIMIT ?1", REM_COLS), 500),
            (format!("SELECT {} FROM reminders WHERE status != 'pending' ORDER BY COALESCE(fired_unix, created_unix) DESC LIMIT ?1", REM_COLS), recent_done.clamp(0, 100)),
        ] {
            let mut stmt = self.conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt.query_map(params![lim], reminder_from).map_err(|e| e.to_string())?;
            out.extend(rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    pub fn reminder_set_status(&mut self, id: i64, status: &str) -> Result<ReminderRow, String> {
        self.conn
            .execute("UPDATE reminders SET status = ?2 WHERE id = ?1", params![id, status])
            .map_err(|e| e.to_string())?;
        self.reminder(id)
    }

    /// After a reminder fired: `next` = the next time for a repeating one, None = finished.
    pub fn reminder_fired(&mut self, id: i64, fired_unix: i64, next: Option<i64>) -> Result<(), String> {
        let r = match next {
            Some(due) => self.conn.execute(
                "UPDATE reminders SET fired_unix = ?2, fire_count = fire_count + 1, due_unix = ?3 WHERE id = ?1",
                params![id, fired_unix, due],
            ),
            None => self.conn.execute(
                "UPDATE reminders SET fired_unix = ?2, fire_count = fire_count + 1, status = 'done' WHERE id = ?1",
                params![id, fired_unix],
            ),
        };
        r.map(|_| ()).map_err(|e| e.to_string())
    }
}

// ---------- scheduled agent runs (tools/schedules.rs decides when / how) ----------

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ScheduleRow {
    pub id: i64,
    pub created_unix: i64,
    pub workspace: String,
    pub goal: String,
    pub model: String,
    /// none | daily | weekdays | weekly
    pub repeat: String,
    pub next_unix: i64,
    /// active | paused | done | deleted
    pub status: String,
    pub last_unix: Option<i64>,
    /// done | needed_approval | stopped | error | missed
    pub last_status: Option<String>,
    pub last_run_id: Option<i64>,
    pub run_count: i64,
}

const SCH_COLS: &str = "id, created_unix, workspace, goal, model, repeat, next_unix, status, last_unix, last_status, last_run_id, run_count";

fn schedule_from(r: &rusqlite::Row) -> rusqlite::Result<ScheduleRow> {
    Ok(ScheduleRow {
        id: r.get(0)?,
        created_unix: r.get(1)?,
        workspace: r.get(2)?,
        goal: r.get(3)?,
        model: r.get(4)?,
        repeat: r.get(5)?,
        next_unix: r.get(6)?,
        status: r.get(7)?,
        last_unix: r.get(8)?,
        last_status: r.get(9)?,
        last_run_id: r.get(10)?,
        run_count: r.get(11)?,
    })
}

impl Store {
    pub fn schedule_add(&mut self, workspace: &str, goal: &str, model: &str, repeat: &str, next_unix: i64) -> Result<ScheduleRow, String> {
        self.conn
            .execute(
                "INSERT INTO schedules (created_unix, workspace, goal, model, repeat, next_unix) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![now_unix(), workspace, goal, model, repeat, next_unix],
            )
            .map_err(|e| e.to_string())?;
        self.schedule(self.conn.last_insert_rowid())
    }

    pub fn schedule(&self, id: i64) -> Result<ScheduleRow, String> {
        self.conn
            .query_row(&format!("SELECT {} FROM schedules WHERE id = ?1", SCH_COLS), params![id], schedule_from)
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("There is no scheduled task #{}.", id))
    }

    /// Everything except deleted ones: active first (soonest first), then paused, then done.
    pub fn schedules(&self) -> Result<Vec<ScheduleRow>, String> {
        let sql = format!(
            "SELECT {} FROM schedules WHERE status != 'deleted'
             ORDER BY CASE status WHEN 'active' THEN 0 WHEN 'paused' THEN 1 ELSE 2 END, next_unix ASC, id ASC LIMIT 200",
            SCH_COLS
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], schedule_from).map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn schedule_set_status(&mut self, id: i64, status: &str, next_unix: Option<i64>) -> Result<ScheduleRow, String> {
        self.conn
            .execute(
                "UPDATE schedules SET status = ?2, next_unix = COALESCE(?3, next_unix) WHERE id = ?1",
                params![id, status, next_unix],
            )
            .map_err(|e| e.to_string())?;
        self.schedule(id)
    }

    /// After a run (or a skipped one): `next` None = it was a one-time task, now done.
    pub fn schedule_after_run(&mut self, id: i64, at: i64, last_status: &str, run_id: Option<i64>, next: Option<i64>) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE schedules SET last_unix = ?2, last_status = ?3, last_run_id = COALESCE(?4, last_run_id),
                    run_count = run_count + CASE WHEN ?3 = 'missed' THEN 0 ELSE 1 END,
                    next_unix = COALESCE(?5, next_unix),
                    status = CASE WHEN ?5 IS NULL THEN 'done' ELSE status END
                 WHERE id = ?1",
                params![id, at, last_status, run_id, next],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

// ---------- the one store the app uses ----------

static STORE: Mutex<Option<Result<Store, String>>> = Mutex::new(None);

/// AICOWORKER_DB=off disables the store (benchmark runs, so test actions
/// don't fill the user's history); AICOWORKER_DB=<path> uses another file.
fn configured_path() -> Option<PathBuf> {
    match std::env::var("AICOWORKER_DB") {
        Ok(v) if v.eq_ignore_ascii_case("off") => None,
        Ok(v) if !v.trim().is_empty() => Some(PathBuf::from(v)),
        _ => {
            let base = std::env::var("APPDATA").or_else(|_| std::env::var("XDG_CONFIG_HOME")).unwrap_or_else(|_| ".".into());
            Some(PathBuf::from(base).join("AiCoworker").join("aicoworker.db"))
        }
    }
}

fn with_store<T>(f: impl FnOnce(&mut Store) -> T) -> Result<T, String> {
    // unit tests of other modules call log_action; they must never touch the real database
    if cfg!(test) {
        return Err("store disabled in tests".into());
    }
    let path = configured_path().ok_or_else(|| "store disabled (AICOWORKER_DB=off)".to_string())?;
    let mut guard = STORE.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_none() {
        *guard = Some(Store::open(&path));
    }
    match guard.as_mut().unwrap() {
        Ok(store) => Ok(f(store)),
        Err(e) => Err(e.clone()),
    }
}

/// Called from permission::log_action for every mutating/privileged action.
pub fn record(workspace: &str, tier: &str, action: &str, success: bool, detail: &str) {
    match with_store(|s| s.record(workspace, tier, action, success, detail)) {
        Ok(Ok(_)) => {}
        Ok(Err(e)) | Err(e) => {
            if !cfg!(test) && !e.contains("disabled") {
                eprintln!("Warning: audit database: {}", e);
            }
        }
    }
}

pub fn status() -> StoreStatus {
    match with_store(|s| s.status()) {
        Ok(st) => st,
        Err(e) => StoreStatus {
            path: configured_path().map(|p| p.display().to_string()).unwrap_or_default(),
            enabled: false,
            rows: 0,
            chain_ok: false,
            head_ok: false,
            problems: vec![e],
            alerts: vec![],
        },
    }
}

pub fn recent(workspace: Option<&str>, limit: i64) -> Result<Vec<StoreRow>, String> {
    with_store(|s| s.recent(workspace, limit))?
}

pub fn run_start(workspace: &str, goal: &str, model: &str) -> Result<i64, String> {
    with_store(|s| s.run_start(workspace, goal, model))?
}

pub fn run_step(id: i64, step: &RunStep) -> Result<(), String> {
    with_store(|s| s.run_step(id, step))?
}

pub fn run_finish(id: i64, status: &str, note: &str) -> Result<(), String> {
    with_store(|s| s.run_finish(id, status, note))?
}

pub fn run_attach_recording(id: i64, file: &str) -> Result<(), String> {
    with_store(|s| s.run_attach_recording(id, file))?
}

pub fn runs(workspace: Option<&str>, limit: i64) -> Result<Vec<RunRow>, String> {
    with_store(|s| s.runs(workspace, limit))?
}

pub fn run_actions(id: i64) -> Result<Vec<StoreRow>, String> {
    with_store(|s| s.run_actions(id))?
}

pub fn schedule_add(workspace: &str, goal: &str, model: &str, repeat: &str, next_unix: i64) -> Result<ScheduleRow, String> {
    with_store(|s| s.schedule_add(workspace, goal, model, repeat, next_unix))?
}

pub fn schedules() -> Result<Vec<ScheduleRow>, String> {
    with_store(|s| s.schedules())?
}

pub fn schedule_set_status(id: i64, status: &str, next_unix: Option<i64>) -> Result<ScheduleRow, String> {
    with_store(|s| s.schedule_set_status(id, status, next_unix))?
}

pub fn schedule_after_run(id: i64, at: i64, last_status: &str, run_id: Option<i64>, next: Option<i64>) -> Result<(), String> {
    with_store(|s| s.schedule_after_run(id, at, last_status, run_id, next))?
}

pub fn reminder_add(workspace: &str, text: &str, due_unix: i64, repeat: &str) -> Result<ReminderRow, String> {
    with_store(|s| s.reminder_add(workspace, text, due_unix, repeat))?
}

pub fn reminders(recent_done: i64) -> Result<Vec<ReminderRow>, String> {
    with_store(|s| s.reminders(recent_done))?
}

pub fn reminder_set_status(id: i64, status: &str) -> Result<ReminderRow, String> {
    with_store(|s| s.reminder_set_status(id, status))?
}

pub fn reminder_fired(id: i64, fired_unix: i64, next: Option<i64>) -> Result<(), String> {
    with_store(|s| s.reminder_fired(id, fired_unix, next))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aicw_store_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("aicoworker.db")
    }

    /// A second connection = "a script running as the same user".
    fn outsider(path: &Path) -> Connection {
        Connection::open(path).unwrap()
    }

    #[test]
    fn schedules_are_stored_run_paused_and_finished() {
        let p = temp_db("sch");
        let mut s = Store::open(&p).unwrap();
        let a = s.schedule_add("C:\\ws", "summarise inbox/ into today.md", "openai/gpt-oss-120b", "weekdays", 5_000).unwrap();
        let b = s.schedule_add("C:\\ws", "tidy downloads", "openai/gpt-oss-120b", "none", 4_000).unwrap();
        assert_eq!(s.schedules().unwrap().iter().map(|r| r.id).collect::<Vec<_>>(), vec![b.id, a.id]);
        s.schedule_after_run(a.id, 5_010, "done", Some(7), Some(91_400)).unwrap();
        s.schedule_after_run(b.id, 4_020, "needed_approval", Some(8), None).unwrap();
        let (a2, b2) = (s.schedule(a.id).unwrap(), s.schedule(b.id).unwrap());
        assert_eq!((a2.status.as_str(), a2.next_unix, a2.run_count, a2.last_run_id), ("active", 91_400, 1, Some(7)));
        assert_eq!((b2.status.as_str(), b2.last_status.as_deref()), ("done", Some("needed_approval")));
        s.schedule_after_run(a.id, 91_500, "missed", None, Some(177_800)).unwrap();
        assert_eq!(s.schedule(a.id).unwrap().run_count, 1, "a skipped run is not counted");
        assert_eq!(s.schedule(a.id).unwrap().last_run_id, Some(7), "keeps the last real run");
        s.schedule_set_status(a.id, "paused", None).unwrap();
        s.schedule_set_status(b.id, "deleted", None).unwrap();
        let list = s.schedules().unwrap();
        assert_eq!((list.len(), list[0].status.as_str()), (1, "paused"));
    }

    #[test]
    fn reminders_are_stored_listed_fired_and_cancelled() {
        let p = temp_db("rem");
        let mut s = Store::open(&p).unwrap();
        let a = s.reminder_add("C:\\ws", "submit report", 2_000, "none").unwrap();
        let b = s.reminder_add("C:\\ws", "drink water", 1_000, "daily").unwrap();
        let c = s.reminder_add("C:\\ws", "call Ali", 3_000, "none").unwrap();
        let list = s.reminders(5).unwrap();
        assert_eq!(list.iter().map(|r| r.id).collect::<Vec<_>>(), vec![b.id, a.id, c.id], "soonest first");
        s.reminder_fired(a.id, 2_010, None).unwrap();
        s.reminder_fired(b.id, 1_005, Some(87_400)).unwrap();
        s.reminder_set_status(c.id, "cancelled").unwrap();
        let (a2, b2) = (s.reminder(a.id).unwrap(), s.reminder(b.id).unwrap());
        assert_eq!((a2.status.as_str(), a2.fire_count, a2.fired_unix), ("done", 1, Some(2_010)));
        assert_eq!((b2.status.as_str(), b2.due_unix, b2.fire_count), ("pending", 87_400, 1));
        let list = s.reminders(5).unwrap();
        assert_eq!(list[0].id, b.id);
        assert_eq!(list.len(), 3);
        drop(s);
        // survives a restart
        let s = Store::open(&p).unwrap();
        assert_eq!(s.reminder(b.id).unwrap().due_unix, 87_400);
        assert!(s.reminder(999).unwrap_err().contains("#999"));
    }

    #[test]
    fn records_and_reads_back_with_a_valid_chain() {
        let p = temp_db("basic");
        let mut s = Store::open(&p).unwrap();
        s.record("C:\\ws", "mutating", "write_file: a.txt", true, "").unwrap();
        s.record("C:\\ws", "privileged", "delete_file: b.txt", false, "declined").unwrap();
        s.record("C:\\other", "mutating", "write_file: c.txt", true, "").unwrap();
        let st = s.status();
        assert!(st.chain_ok && st.head_ok && st.problems.is_empty(), "{:?}", st);
        assert_eq!(st.rows, 3);
        let ws_rows = s.recent(Some("C:\\ws"), 50).unwrap();
        assert_eq!(ws_rows.len(), 2);
        assert_eq!(ws_rows[0].action, "delete_file: b.txt", "newest first");
        assert_eq!(s.recent(None, 50).unwrap().len(), 3);
        // reopening (= app restart) keeps the chain valid
        drop(s);
        let s2 = Store::open(&p).unwrap();
        assert!(s2.status().chain_ok && s2.alerts.is_empty());
    }

    #[test]
    fn an_edited_row_is_detected() {
        let p = temp_db("edit");
        let mut s = Store::open(&p).unwrap();
        for i in 0..3 {
            s.record("ws", "privileged", &format!("delete_file: f{}.txt", i), true, "").unwrap();
        }
        outsider(&p).execute("UPDATE audit SET action = 'list_directory: .' WHERE id = 2", []).unwrap();
        let st = s.status();
        assert!(!st.chain_ok);
        assert!(st.problems.iter().any(|m| m.contains("row #2 was changed")), "{:?}", st.problems);
        // the next action writes an alert row first, then the action
        s.record("ws", "mutating", "write_file: x.txt", true, "").unwrap();
        assert_eq!(s.alerts.len(), 1);
        let rows = s.recent(None, 10).unwrap();
        assert_eq!(rows[1].action, "AUDIT_TAMPER_DETECTED");
        assert!(rows[1].detail.contains("row #2 was changed"), "{}", rows[1].detail);
        // a workspace-filtered view still shows the alarm
        assert!(s.recent(Some("ws"), 10).unwrap().iter().any(|r| r.action == "AUDIT_TAMPER_DETECTED"));
        // the same break doesn't raise a new alert on every later action
        s.record("ws", "mutating", "write_file: y.txt", true, "").unwrap();
        assert_eq!(s.alerts.len(), 1);
    }

    #[test]
    fn deleted_rows_are_detected() {
        let p = temp_db("delete");
        let mut s = Store::open(&p).unwrap();
        for i in 0..4 {
            s.record("ws", "privileged", &format!("act {}", i), true, "").unwrap();
        }
        // a row in the middle
        outsider(&p).execute("DELETE FROM audit WHERE id = 2", []).unwrap();
        assert!(s.status().problems.iter().any(|m| m.contains("row #3 does not follow")));
        // the newest row: the chain of the remaining rows is still valid,
        // only the in-memory head notices
        let p2 = temp_db("delete_tail");
        let mut t = Store::open(&p2).unwrap();
        for i in 0..3 {
            t.record("ws", "privileged", &format!("act {}", i), true, "").unwrap();
        }
        outsider(&p2).execute("DELETE FROM audit WHERE id = 3", []).unwrap();
        let st = t.status();
        assert!(st.chain_ok, "remaining rows are a valid chain");
        assert!(!st.head_ok);
        assert!(st.problems.iter().any(|m| m.contains("rows after #2 were removed")), "{:?}", st.problems);
        // everything
        outsider(&p2).execute("DELETE FROM audit", []).unwrap();
        assert!(t.status().problems.iter().any(|m| m.contains("all rows were deleted")));
    }

    /// The attack a hash chain alone can't stop: rewrite the whole log and
    /// recompute every hash. The in-memory head catches it while the app runs.
    #[test]
    fn a_fully_rehashed_rewrite_is_caught_by_the_head_check() {
        let p = temp_db("rehash");
        let mut s = Store::open(&p).unwrap();
        s.record("ws", "privileged", "execute_command: del secrets.txt", true, "").unwrap();
        s.record("ws", "mutating", "write_file: notes.txt", true, "").unwrap();
        {
            let c = outsider(&p);
            c.execute("DELETE FROM audit", []).unwrap();
            let h1 = row_hash(GENESIS, 1, 100, "ws", "mutating", "write_file: notes.txt", true, "");
            c.execute(
                "INSERT INTO audit VALUES (1, 100, 'ws', 'mutating', 'write_file: notes.txt', 1, '', ?1, ?2)",
                params![GENESIS, h1],
            )
            .unwrap();
        }
        let st = s.status();
        assert!(st.chain_ok, "the forged log is internally consistent");
        assert!(!st.head_ok, "but it does not end with the row the app wrote");
        s.record("ws", "safe", "next", true, "").unwrap();
        assert_eq!(s.alerts.len(), 1, "{:?}", s.alerts);
    }

    #[test]
    fn rows_added_outside_the_app_are_detected() {
        let p = temp_db("insert");
        let mut s = Store::open(&p).unwrap();
        s.record("ws", "mutating", "a", true, "").unwrap();
        let (id, prev) = s.head.clone().unwrap();
        let h = row_hash(&prev, id + 1, 1, "ws", "safe", "fake", true, "");
        outsider(&p)
            .execute("INSERT INTO audit VALUES (?1, 1, 'ws', 'safe', 'fake', 1, '', ?2, ?3)", params![id + 1, prev, h])
            .unwrap();
        assert!(s.status().problems.iter().any(|m| m.contains("were added outside the app")));
    }

    #[test]
    fn a_broken_chain_at_startup_raises_an_alert() {
        let p = temp_db("startup");
        {
            let mut s = Store::open(&p).unwrap();
            s.record("ws", "mutating", "a", true, "").unwrap();
            s.record("ws", "mutating", "b", true, "").unwrap();
        }
        outsider(&p).execute("UPDATE audit SET success = 0 WHERE id = 1", []).unwrap();
        let s = Store::open(&p).unwrap();
        assert_eq!(s.alerts.len(), 1);
        assert!(s.alerts[0].contains("when the app started"));
        // the alert row is chained on, so the status still reports the old break
        assert!(s.status().problems.iter().any(|m| m.contains("row #1 was changed")));
        assert!(s.status().head_ok);
    }

    #[test]
    fn run_history_adds_steps_and_ends_once() {
        let p = temp_db("runs");
        let mut s = Store::open(&p).unwrap();
        let id = s.run_start("C:\\ws", "  Close Notepad  ", "openai/gpt-oss-120b").unwrap();
        assert_eq!(s.run(id).unwrap().status, "running");
        assert_eq!(s.run(id).unwrap().goal, "Close Notepad");
        // step 1: paused for approval
        let wait = RunStep { status: "waiting".into(), model: "openai/gpt-oss-120b".into(), tool_calls: Some(1), approval_asked: true, api_calls: 2, prompt_tokens: 900, completion_tokens: 100, total_tokens: 1000, active_ms: 1500, ..Default::default() };
        s.run_step(id, &wait).unwrap();
        // step 2: approved, finished on a backup model
        let done = RunStep { status: "done".into(), answer: Some("Closed it.".into()), model: "openai/gpt-oss-20b".into(), tool_calls: Some(2), tool_errors: Some(1), approval_given: true, api_calls: 1, prompt_tokens: 400, completion_tokens: 50, total_tokens: 450, active_ms: 800, ..Default::default() };
        s.run_step(id, &done).unwrap();
        let r = s.run(id).unwrap();
        assert_eq!(r.status, "done");
        assert_eq!(r.answer, "Closed it.");
        assert_eq!(r.model, "openai/gpt-oss-120b → openai/gpt-oss-20b", "backup switch is kept");
        assert_eq!((r.tool_calls, r.tool_errors), (2, 1), "totals replace");
        assert_eq!((r.approvals_asked, r.approvals_given), (1, 1));
        assert_eq!((r.api_calls, r.total_tokens, r.prompt_tokens, r.active_ms), (3, 1450, 1300, 2300), "counters add up");
        assert!(r.ended_unix.is_some());
        // an ended run takes no more steps and keeps its status
        assert!(s.run_step(id, &done).unwrap_err().contains("already ended"));
        s.run_finish(id, "declined", "x").unwrap();
        assert_eq!(s.run(id).unwrap().status, "done");
        assert!(s.run_finish(id, "done", "").is_err(), "the app can only set declined/error");
    }

    #[test]
    fn run_history_declined_interrupted_and_listing() {
        let p = temp_db("runs2");
        {
            let mut s = Store::open(&p).unwrap();
            let a = s.run_start("C:\\ws", "delete old logs", "m").unwrap();
            s.run_step(a, &RunStep { status: "waiting".into(), approval_asked: true, ..Default::default() }).unwrap();
            s.run_finish(a, "declined", "You declined \"delete_file\".").unwrap();
            assert_eq!(s.run(a).unwrap().status, "declined");
            assert!(s.run(a).unwrap().answer.contains("declined"));
            s.run_start("C:\\other", "left running when the app closed", "m").unwrap();
            let c = s.run_start("C:\\ws", "make a deck", "m").unwrap();
            s.run_attach_recording(c, "1764500000000.json").unwrap();
        }
        // reopening = a new app session: open runs were cut off
        let s = Store::open(&p).unwrap();
        let all = s.runs(None, 50).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].goal, "make a deck", "newest first");
        assert_eq!(all[0].recording, "1764500000000.json");
        assert_eq!(all[0].status, "interrupted");
        assert_eq!(all[1].status, "interrupted");
        assert_eq!(all[2].status, "declined", "an ended run is not touched");
        assert_eq!(s.runs(Some("C:\\ws"), 50).unwrap().len(), 2);
    }

    #[test]
    fn run_actions_are_the_runs_audit_rows() {
        let p = temp_db("runacts");
        let mut s = Store::open(&p).unwrap();
        s.record("C:\\ws", "mutating", "before the run", true, "").unwrap();
        let id = s.run_start("C:\\ws", "goal", "m").unwrap();
        // back-date the run start so "before" falls outside its window
        let before_ts = s.recent(None, 1).unwrap()[0].timestamp_unix;
        s.conn.execute("UPDATE audit SET timestamp_unix = ?1 WHERE action = 'before the run'", params![before_ts - 100]).unwrap();
        s.head = s.last_row().unwrap();
        s.known_breaks = s.verify_chain(); // our own edit, not a tamper alarm for this test
        s.record("C:\\ws", "mutating", "write_file: a.txt", true, "").unwrap();
        s.record("C:\\other", "mutating", "other workspace", true, "").unwrap();
        s.record("C:\\ws", "privileged", "delete_file: b.txt", false, "declined").unwrap();
        let acts: Vec<String> = s.run_actions(id).unwrap().into_iter().map(|r| r.action).collect();
        assert_eq!(acts, ["write_file: a.txt", "delete_file: b.txt"], "only this workspace, only while it ran, oldest first");
    }
}
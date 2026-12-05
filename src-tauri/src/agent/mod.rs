pub mod model_client;
pub mod dispatch;
pub mod orchestrator;
pub mod mcp; 
pub mod events;
pub mod routing;
pub mod claims;
pub mod checklist;
pub mod prompt;

tokio::task_local! {
    /// true while a SCHEDULED run is going (nobody at the PC). Set with
    /// `UNATTENDED.scope(true, future)`; tool commands and the live events
    /// check it with `is_unattended()`.
    pub static UNATTENDED: bool;
    /// The goal the user approved for the scheduled run that is going now.
    pub static SCHEDULED_GOAL: String;
}

/// The approved goal of the current scheduled run (None outside scheduled runs).
pub fn scheduled_goal() -> Option<String> {
    SCHEDULED_GOAL.try_with(|g| g.clone()).ok()
}

/// Is the current agent run a scheduled one (no user present)?
pub fn is_unattended() -> bool {
    UNATTENDED.try_with(|v| *v).unwrap_or(false)
}

/// For bench_run: pick the vision model (describe_image) for a run.
pub use crate::tools::vision::configure as configure_vision;

use serde::Serialize;
use serde_json::Value;

/// Wire-friendly version of orchestrator::LoopOutcome, returned to
/// whatever calls run_agent_tool. Tagged so the frontend (whenever
/// it exists) can switch on `status` directly.
#[derive(Serialize)]
#[serde(tag = "status")]
pub enum AgentStepResult {
    Done { messages: Vec<model_client::ChatMessage>, answer: String },
    AwaitingConfirmation {
        messages: Vec<model_client::ChatMessage>,
        tool_name: String,
        arguments: Value,
    },
    StoppedForSafety { messages: Vec<model_client::ChatMessage>, reason: String },
    Error { message: String },
}
//! Session-only controls for model-initiated task suggestions.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProactivityAction {
    Inspect,
    FocusTwoHours,
    EndFocus,
    PauseTask,
    ResumeTask,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProactivityStatus {
    Ready,
    TaskUnavailable,
    LimitReached,
    DesktopUnusable,
    StaleContext,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProactivityView {
    pub focus_remaining_ms: Option<u64>,
    pub task_remaining_ms: Option<u64>,
    pub task_available: bool,
    pub status: ProactivityStatus,
}

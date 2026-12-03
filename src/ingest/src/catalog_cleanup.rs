//! Signed control and read-only progress for the Data Worker's legacy catalog cleanup.

use serde::{Deserialize, Serialize};

pub const PATH: &str = "/data/catalog-cleanup";

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Start {
        instance: String,
        operation_id: String,
        tables: Vec<String>,
    },
    Status {
        instance: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        operation_id: Option<String>,
    },
}

impl Command {
    pub fn instance(&self) -> &str {
        match self {
            Self::Start { instance, .. } | Self::Status { instance, .. } => instance,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Idle,
    Running,
    PausedForDeletion,
    Done,
    Failed,
}

impl State {
    pub fn active(self) -> bool {
        matches!(self, Self::Running | Self::PausedForDeletion)
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Status {
    pub state: State,
    pub operation_id: Option<String>,
    pub current_table: Option<String>,
    pub tables_left: Vec<String>,
    pub batches_done: usize,
    pub last_error: Option<String>,
    pub started_ms: Option<i64>,
    pub updated_ms: Option<i64>,
}

impl Status {
    pub fn active(&self) -> bool {
        self.state.active()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Admission<T> {
    Start,
    Replay(T),
    ApprovalMismatch,
    AlreadyRunning,
}

/// A recorded approval owns its original table list and result, even after a later approval
/// becomes current. The caller supplies the record for the requested approval ID, if it exists.
pub fn admit_start<T>(
    tables: &[String],
    recorded: Option<(&[String], T)>,
    current: State,
) -> Admission<T> {
    match recorded {
        Some((approved, prior)) if approved == tables => Admission::Replay(prior),
        Some(_) => Admission::ApprovalMismatch,
        None if current.active() => Admission::AlreadyRunning,
        None => Admission::Start,
    }
}

//! Core domain data models for BiteFoundry WorkStack.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Open,
    Started,
    Done,
    Dropped,
}

impl TaskStatus {
    pub const ALL: [Self; 4] = [Self::Open, Self::Started, Self::Done, Self::Dropped];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Started => "started",
            Self::Done => "done",
            Self::Dropped => "dropped",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Started => "Started",
            Self::Done => "Done",
            Self::Dropped => "Dropped",
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Open | Self::Started)
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "started" | "in_progress" | "doing" | "active" => Self::Started,
            "done" | "completed" | "closed" => Self::Done,
            "dropped" | "cancelled" | "canceled" => Self::Dropped,
            _ => Self::Open,
        }
    }

    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" | "todo" => Some(Self::Open),
            "started" | "in_progress" | "doing" => Some(Self::Started),
            "done" | "completed" => Some(Self::Done),
            "dropped" | "cancelled" | "canceled" => Some(Self::Dropped),
            _ => None,
        }
    }

    pub const fn col_index(self) -> usize {
        match self {
            Self::Open => 0,
            Self::Started => 1,
            Self::Done => 2,
            Self::Dropped => 3,
        }
    }

    pub const fn from_col_index(idx: usize) -> Self {
        match idx {
            0 => Self::Open,
            1 => Self::Started,
            2 => Self::Done,
            _ => Self::Dropped,
        }
    }

    pub const fn next_col(self) -> Self {
        match self {
            Self::Open => Self::Started,
            Self::Started => Self::Done,
            Self::Done => Self::Dropped,
            Self::Dropped => Self::Dropped,
        }
    }

    pub const fn prev_col(self) -> Self {
        match self {
            Self::Open => Self::Open,
            Self::Started => Self::Open,
            Self::Done => Self::Started,
            Self::Dropped => Self::Done,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Priority {
    P0,
    P1,
    P2,
    P3,
}

impl Priority {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::P0 => "P0",
            Self::P1 => "P1",
            Self::P2 => "P2",
            Self::P3 => "P3",
        }
    }

    pub const fn weight(self) -> i32 {
        match self {
            Self::P0 => 40,
            Self::P1 => 30,
            Self::P2 => 20,
            Self::P3 => 10,
        }
    }

    pub const fn cycle(self) -> Self {
        match self {
            Self::P0 => Self::P1,
            Self::P1 => Self::P2,
            Self::P2 => Self::P3,
            Self::P3 => Self::P0,
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        Self::parse_strict(raw).unwrap_or(Self::P2)
    }

    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "P0" | "0" | "URGENT" | "CRITICAL" => Some(Self::P0),
            "P1" | "1" | "HIGH" => Some(Self::P1),
            "P2" | "2" | "MEDIUM" | "NORMAL" => Some(Self::P2),
            "P3" | "3" | "LOW" => Some(Self::P3),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ObjectiveStatus {
    Active,
    Done,
    Archived,
}

impl ObjectiveStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Done => "done",
            Self::Archived => "archived",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "done" | "completed" => Self::Done,
            "archived" => Self::Archived,
            _ => Self::Active,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorklogKind {
    Checkin,
    Note,
    Checkpoint,
}

impl WorklogKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Checkin => "checkin",
            Self::Note => "note",
            Self::Checkpoint => "checkpoint",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "checkin" => Self::Checkin,
            "checkpoint" => Self::Checkpoint,
            _ => Self::Note,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InboxStatus {
    Inbox,
    Linked,
    Converted,
    Dismissed,
}

impl InboxStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Linked => "linked",
            Self::Converted => "converted",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "linked" => Self::Linked,
            "converted" => Self::Converted,
            "dismissed" => Self::Dismissed,
            _ => Self::Inbox,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Objective {
    pub id: String,
    pub quarter: String,
    pub title: String,
    pub status: ObjectiveStatus,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyResult {
    pub id: String,
    pub objective_id: String,
    pub title: String,
    pub target: String,
    pub progress: u8,
    pub status: String,
    pub position: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ObjectiveWithKrs {
    pub objective: Objective,
    pub key_results: Vec<KeyResult>,
    pub average_progress: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub status: TaskStatus,
    pub priority: Priority,
    pub due: Option<String>,
    pub scheduled: Option<String>,
    pub estimate_minutes: Option<i64>,
    pub tags: Vec<String>,
    pub parent_id: Option<String>,
    pub source_plugin: Option<String>,
    pub source_ref: Option<String>,
    pub source_url: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct NewTask {
    pub title: String,
    pub detail: String,
    pub status: Option<TaskStatus>,
    pub priority: Option<Priority>,
    pub due: Option<String>,
    pub scheduled: Option<String>,
    pub estimate_minutes: Option<i64>,
    pub tags: Vec<String>,
    pub parent_id: Option<String>,
    pub objective_ids: Vec<String>,
    pub source_plugin: Option<String>,
    pub source_ref: Option<String>,
    pub source_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub detail: Option<String>,
    pub status: Option<TaskStatus>,
    pub priority: Option<Priority>,
    pub due: Option<Option<String>>,
    pub scheduled: Option<Option<String>>,
    pub estimate_minutes: Option<Option<i64>>,
    pub tags: Option<Vec<String>>,
    pub objective_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Subtask {
    pub id: i64,
    pub task_id: String,
    pub title: String,
    pub done: bool,
    pub position: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointMeta {
    #[serde(default)]
    pub done: Vec<String>,
    #[serde(default)]
    pub next: Vec<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorklogEntry {
    pub id: i64,
    pub day: String,
    pub kind: WorklogKind,
    pub task_id: Option<String>,
    pub minutes: Option<i64>,
    pub text: String,
    pub meta: CheckpointMeta,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxItem {
    pub id: String,
    pub plugin_id: String,
    pub source_ref: String,
    pub source_url: Option<String>,
    pub title: String,
    pub summary: String,
    pub status: InboxStatus,
    pub linked_task_id: Option<String>,
    pub fetched_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PulledInboxItem {
    pub plugin_id: String,
    pub source_ref: String,
    pub source_url: Option<String>,
    pub title: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskDetail {
    pub task: Task,
    pub objective_ids: Vec<String>,
    pub blocker_ids: Vec<String>,
    pub blocking_ids: Vec<String>,
    pub subtasks: Vec<Subtask>,
    pub worklogs: Vec<WorklogEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchHit {
    pub kind: String,
    pub id: String,
    pub title: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FocusItem {
    pub task: Task,
    pub reason: String,
    pub score: i32,
    pub is_blocked: bool,
    pub open_blockers: Vec<String>,
    pub objective_ids: Vec<String>,
    pub subtask_done: usize,
    pub subtask_total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FocusBoard {
    pub day: String,
    pub queue: Vec<FocusItem>,
    pub blocked: Vec<FocusItem>,
    pub today_checkin: Option<String>,
    pub completed_today: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DayReview {
    pub day: String,
    pub checkin: Option<String>,
    pub completed_tasks: Vec<Task>,
    pub started_tasks: Vec<Task>,
    pub worklogs: Vec<WorklogEntry>,
    pub total_minutes: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DayMetric {
    pub day: String,
    pub completed: usize,
    pub minutes: i64,
    pub checkin: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WeeklySummary {
    pub start_day: String,
    pub end_day: String,
    pub days: Vec<DayMetric>,
    pub completed_tasks: Vec<Task>,
    pub worklogs: Vec<WorklogEntry>,
    pub objectives: Vec<ObjectiveWithKrs>,
    pub total_minutes: i64,
    pub checkins_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskContext {
    pub task: Task,
    pub objectives: Vec<ObjectiveWithKrs>,
    pub blockers: Vec<Task>,
    pub blocking: Vec<Task>,
    pub subtasks: Vec<Subtask>,
    pub recent_worklogs: Vec<WorklogEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoAction {
    DeleteCreatedTask {
        task_id: String,
        inbox_id: String,
        created_updated_at: String,
        label: String,
    },
    RestoreTaskStatus {
        task_id: String,
        previous: TaskStatus,
        label: String,
    },
    RestoreTaskPriority {
        task_id: String,
        previous: Priority,
        label: String,
    },
    RestoreInboxStatus {
        inbox_id: String,
        previous: InboxStatus,
        previous_linked: Option<String>,
        label: String,
    },
    RestoreKrProgress {
        kr_id: String,
        previous: u8,
        label: String,
    },
    RestoreSubtaskDone {
        subtask_id: i64,
        previous: bool,
        label: String,
    },
}

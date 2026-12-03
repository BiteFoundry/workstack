//! Deterministic Focus ranking engine.
//!
//! Priority order:
//! 1. Overdue tasks
//! 2. Due or Scheduled Today
//! 3. Started (in progress)
//! 4. Priority (`P0` > `P1` > `P2` > `P3`)
//! 5. Active Objective alignment tie-break
//!
//! Tasks with open blockers are placed cleanly in `FocusBoard::blocked` so the main queue
//! stays immediately actionable.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use chrono::NaiveDate;

use crate::{
    models::{FocusBoard, FocusItem, ObjectiveStatus, TaskStatus, WorklogKind},
    storage::WorkStore,
};

pub fn compute_focus_board(store: &WorkStore, today: NaiveDate) -> Result<FocusBoard> {
    let day_str = today.format("%Y-%m-%d").to_string();
    let tasks = store.list_tasks(None)?;
    let active_objectives: HashSet<String> = store
        .list_objectives()?
        .into_iter()
        .filter(|o| o.objective.status == ObjectiveStatus::Active)
        .map(|o| o.objective.id)
        .collect();

    let task_status_map: HashMap<&str, TaskStatus> =
        tasks.iter().map(|t| (t.id.as_str(), t.status)).collect();

    let completed_today = tasks
        .iter()
        .filter(|t| {
            t.status == TaskStatus::Done
                && t.completed_at
                    .as_deref()
                    .is_some_and(|ts| ts.starts_with(&day_str))
        })
        .count();

    let today_checkin = store
        .list_worklogs_for_day(&day_str)?
        .into_iter()
        .rev()
        .find(|w| w.kind == WorklogKind::Checkin)
        .map(|w| w.text);

    let all_obj_links = store.all_task_objective_map()?;
    let all_deps = store.all_task_blocker_map()?;
    let subtask_counts = store.all_subtask_counts()?;

    let mut queue = Vec::new();
    let mut blocked = Vec::new();

    for task in &tasks {
        if !task.status.is_active() {
            continue;
        }
        let objective_ids = all_obj_links.get(&task.id).cloned().unwrap_or_default();
        let open_blockers: Vec<String> = all_deps
            .get(&task.id)
            .into_iter()
            .flatten()
            .filter(|bid| {
                task_status_map
                    .get(bid.as_str())
                    .is_some_and(|st| st.is_active())
            })
            .cloned()
            .collect();
        let is_blocked = !open_blockers.is_empty();
        let (subtask_done, subtask_total) = subtask_counts.get(&task.id).copied().unwrap_or((0, 0));

        let mut score: i32 = task.priority.weight();
        let mut reasons: Vec<&'static str> = Vec::new();

        if let Some(due_str) = task.due.as_deref() {
            if let Ok(due_date) = NaiveDate::parse_from_str(due_str, "%Y-%m-%d") {
                if due_date < today {
                    score += 500;
                    reasons.push("Overdue");
                } else if due_date == today {
                    score += 320;
                    reasons.push("Due today");
                } else if (due_date - today).num_days() <= 2 {
                    score += 120;
                    reasons.push("Due soon");
                }
            }
        }

        if task.scheduled.as_deref() == Some(day_str.as_str()) {
            score += 240;
            if !reasons.contains(&"Due today") {
                reasons.push("Scheduled today");
            }
        }

        if task.status == TaskStatus::Started {
            score += 180;
            reasons.push("Started");
        }

        if objective_ids
            .iter()
            .any(|oid| active_objectives.contains(oid))
        {
            score += 25;
        }

        let reason = if is_blocked {
            format!("Blocked by {}", open_blockers.join(", "))
        } else if !reasons.is_empty() {
            reasons.join(" · ")
        } else {
            format!("{} ready", task.priority.as_str())
        };

        let item = FocusItem {
            task: task.clone(),
            reason,
            score,
            is_blocked,
            open_blockers,
            objective_ids,
            subtask_done,
            subtask_total,
        };

        if is_blocked {
            blocked.push(item);
        } else {
            queue.push(item);
        }
    }

    let sort_fn = |a: &FocusItem, b: &FocusItem| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.task.priority.cmp(&b.task.priority))
            .then_with(|| a.task.id.cmp(&b.task.id))
    };
    queue.sort_by(sort_fn);
    blocked.sort_by(sort_fn);

    Ok(FocusBoard {
        day: day_str,
        queue,
        blocked,
        today_checkin,
        completed_today,
    })
}

//! Deterministic Focus ranking engine.
//!
//! Priority order (strict: each level outranks every combination of the levels below it):
//! 1. Overdue tasks
//! 2. Due or Scheduled Today
//! 3. Started (in progress)
//! 4. Due soon (within two days)
//! 5. Priority (`P0` > `P1` > `P2` > `P3`)
//! 6. Active Objective alignment tie-break
//!
//! Tasks with open blockers are placed cleanly in `FocusBoard::blocked` so the main queue
//! stays immediately actionable.

use std::collections::HashSet;

use anyhow::Result;
use chrono::NaiveDate;

use crate::{
    models::{FocusBoard, FocusItem, ObjectiveStatus, TaskStatus, WorklogKind},
    storage::WorkStore,
};

// Tier bonuses: each one exceeds the sum of every tier below it (priority weights are 10..=40).
const OVERDUE_BONUS: i32 = 10_000;
const TODAY_BONUS: i32 = 1_000;
const STARTED_BONUS: i32 = 300;
const DUE_SOON_BONUS: i32 = 100;
const ACTIVE_OKR_BONUS: i32 = 5;

pub fn compute_focus_board(store: &WorkStore, today: NaiveDate) -> Result<FocusBoard> {
    let day_str = today.format("%Y-%m-%d").to_string();
    let tasks = store.list_active_tasks()?;
    let active_objectives: HashSet<String> = store
        .list_objectives()?
        .into_iter()
        .filter(|o| o.objective.status == ObjectiveStatus::Active)
        .map(|o| o.objective.id)
        .collect();

    // Only open/started tasks block: done and dropped blockers are not in this set.
    let active_ids: HashSet<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
    let completed_today = store.count_completed_on(&day_str)?;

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
        let objective_ids = all_obj_links.get(&task.id).cloned().unwrap_or_default();
        let open_blockers: Vec<String> = all_deps
            .get(&task.id)
            .into_iter()
            .flatten()
            .filter(|bid| active_ids.contains(bid.as_str()))
            .cloned()
            .collect();
        let is_blocked = !open_blockers.is_empty();
        let (subtask_done, subtask_total) = subtask_counts.get(&task.id).copied().unwrap_or((0, 0));

        let mut score: i32 = task.priority.weight();
        let mut reasons: Vec<&'static str> = Vec::new();

        let due_date = task
            .due
            .as_deref()
            .and_then(|due| NaiveDate::parse_from_str(due, "%Y-%m-%d").ok());
        let due_today = due_date == Some(today);
        let scheduled_today = task.scheduled.as_deref() == Some(day_str.as_str());
        match due_date {
            Some(due) if due < today => {
                score += OVERDUE_BONUS;
                reasons.push("Overdue");
            }
            Some(_) if due_today => reasons.push("Due today"),
            Some(due) if (due - today).num_days() <= 2 => {
                score += DUE_SOON_BONUS;
                reasons.push("Due soon");
            }
            _ => {}
        }

        if due_today || scheduled_today {
            score += TODAY_BONUS;
            if !due_today {
                reasons.push("Scheduled today");
            }
        }

        if task.status == TaskStatus::Started {
            score += STARTED_BONUS;
            reasons.push("Started");
        }

        if objective_ids
            .iter()
            .any(|oid| active_objectives.contains(oid))
        {
            score += ACTIVE_OKR_BONUS;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{NewTask, Priority};

    fn add(store: &WorkStore, title: &str, priority: Priority, due: Option<&str>) -> String {
        store
            .create_task(NewTask {
                title: title.into(),
                priority: Some(priority),
                due: due.map(str::to_string),
                ..Default::default()
            })
            .unwrap()
            .id
    }

    fn queue_titles(store: &WorkStore, today: NaiveDate) -> Vec<String> {
        compute_focus_board(store, today)
            .unwrap()
            .queue
            .into_iter()
            .map(|item| item.task.title)
            .collect()
    }

    #[test]
    fn overdue_outranks_due_and_scheduled_today_and_started() {
        let store = WorkStore::open_in_memory().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        add(&store, "Overdue report", Priority::P3, Some("2026-12-01"));
        let busy = add(&store, "Due today item", Priority::P1, Some("2026-12-04"));
        store
            .update_task(
                &busy,
                crate::models::TaskPatch {
                    scheduled: Some(Some("2026-12-04".into())),
                    status: Some(TaskStatus::Started),
                    ..Default::default()
                },
            )
            .unwrap();
        add(&store, "Due soon", Priority::P0, Some("2026-12-05"));

        assert_eq!(
            queue_titles(&store, today),
            ["Overdue report", "Due today item", "Due soon"]
        );
    }

    #[test]
    fn board_counts_today_completions_and_only_open_blockers() {
        let store = WorkStore::open_in_memory().unwrap();
        let shipped = add(&store, "Shipped", Priority::P1, None);
        let done = store.set_task_status(&shipped, TaskStatus::Done).unwrap();
        let today =
            NaiveDate::parse_from_str(&done.completed_at.unwrap()[..10], "%Y-%m-%d").unwrap();
        let open_blocker = add(&store, "Open blocker", Priority::P3, None);
        let dropped = add(&store, "Dropped blocker", Priority::P3, None);
        store
            .set_task_status(&dropped, TaskStatus::Dropped)
            .unwrap();
        let waiting = add(&store, "Waiting", Priority::P0, None);
        store.add_dependency(&waiting, &open_blocker).unwrap();
        let unblocked = add(&store, "Unblocked", Priority::P1, None);
        store.add_dependency(&unblocked, &shipped).unwrap();
        store.add_dependency(&unblocked, &dropped).unwrap();
        let step = store.add_subtask(&unblocked, "Step one").unwrap();
        store.add_subtask(&unblocked, "Step two").unwrap();
        store.toggle_subtask(step.id).unwrap();

        let board = compute_focus_board(&store, today).unwrap();
        assert_eq!(board.completed_today, 1);
        assert_eq!(queue_titles(&store, today), ["Unblocked", "Open blocker"]);
        assert_eq!(
            (board.queue[0].subtask_done, board.queue[0].subtask_total),
            (1, 2)
        );
        assert!(board.queue[0].open_blockers.is_empty());
        assert_eq!(board.blocked.len(), 1);
        assert_eq!(board.blocked[0].task.title, "Waiting");
        assert_eq!(board.blocked[0].open_blockers, [open_blocker]);
        let tomorrow = today.succ_opt().unwrap();
        assert_eq!(
            compute_focus_board(&store, tomorrow)
                .unwrap()
                .completed_today,
            0
        );
    }

    #[test]
    fn priority_outranks_active_objective_tie_break() {
        let store = WorkStore::open_in_memory().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let objective = store.create_objective("2026-Q4", "Ship").unwrap();
        store
            .create_task(NewTask {
                title: "Aligned P2".into(),
                priority: Some(Priority::P2),
                objective_ids: vec![objective.id],
                ..Default::default()
            })
            .unwrap();
        add(&store, "Plain P1", Priority::P1, None);
        add(&store, "Plain P2", Priority::P2, None);

        assert_eq!(
            queue_titles(&store, today),
            ["Plain P1", "Aligned P2", "Plain P2"]
        );
    }
}

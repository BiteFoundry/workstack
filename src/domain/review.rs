//! Daily & Weekly reviews, Markdown reports, and unified AI-ready `context <T-ID>`.

use anyhow::{anyhow, Result};
use chrono::{Duration, NaiveDate};

use crate::{
    domain::quick_add::format_minutes,
    models::{DayMetric, DayReview, TaskContext, TaskStatus, WeeklySummary, WorklogKind},
    storage::WorkStore,
};

pub fn build_day_review(store: &WorkStore, day: NaiveDate) -> Result<DayReview> {
    let day_str = day.format("%Y-%m-%d").to_string();
    let tasks = store.list_tasks(None)?;
    let completed_tasks = tasks
        .iter()
        .filter(|t| {
            t.status == TaskStatus::Done
                && t.completed_at
                    .as_deref()
                    .is_some_and(|ts| ts.starts_with(&day_str))
        })
        .cloned()
        .collect();
    let started_tasks = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Started)
        .cloned()
        .collect();
    let worklogs = store.list_worklogs_for_day(&day_str)?;
    let checkin = worklogs
        .iter()
        .rev()
        .find(|w| w.kind == WorklogKind::Checkin)
        .map(|w| w.text.clone());
    let total_minutes = worklogs.iter().filter_map(|w| w.minutes).sum();

    Ok(DayReview {
        day: day_str,
        checkin,
        completed_tasks,
        started_tasks,
        worklogs,
        total_minutes,
    })
}

pub fn build_weekly_summary(store: &WorkStore, end_day: NaiveDate) -> Result<WeeklySummary> {
    let start_day = end_day - Duration::days(6);
    let start_str = start_day.format("%Y-%m-%d").to_string();
    let end_str = end_day.format("%Y-%m-%d").to_string();

    let tasks = store.list_tasks(None)?;
    let completed_tasks: Vec<_> = tasks
        .into_iter()
        .filter(|t| {
            t.status == TaskStatus::Done
                && t.completed_at.as_deref().is_some_and(|ts| {
                    let prefix = ts.get(..10).unwrap_or(ts);
                    prefix >= start_str.as_str() && prefix <= end_str.as_str()
                })
        })
        .collect();

    let worklogs = store.list_worklogs_range(&start_str, &end_str)?;
    let objectives = store.list_objectives()?;

    let mut days = Vec::with_capacity(7);
    let mut checkins_count = 0usize;
    let mut total_minutes = 0i64;
    for offset in 0..7 {
        let d = start_day + Duration::days(offset);
        let ds = d.format("%Y-%m-%d").to_string();
        let completed = completed_tasks
            .iter()
            .filter(|t| {
                t.completed_at
                    .as_deref()
                    .is_some_and(|ts| ts.starts_with(&ds))
            })
            .count();
        let minutes: i64 = worklogs
            .iter()
            .filter(|w| w.day == ds)
            .filter_map(|w| w.minutes)
            .sum();
        let checkin = worklogs
            .iter()
            .rev()
            .find(|w| w.day == ds && w.kind == WorklogKind::Checkin)
            .map(|w| w.text.clone());
        if checkin.is_some() {
            checkins_count += 1;
        }
        total_minutes += minutes;
        days.push(DayMetric {
            day: ds,
            completed,
            minutes,
            checkin,
        });
    }

    Ok(WeeklySummary {
        start_day: start_str,
        end_day: end_str,
        days,
        completed_tasks,
        worklogs,
        objectives,
        total_minutes,
        checkins_count,
    })
}

pub fn render_daily_markdown(review: &DayReview) -> String {
    let mut out = String::new();
    out.push_str(&format!("# Daily Review — {}\n\n", review.day));
    if let Some(ci) = &review.checkin {
        out.push_str(&format!("- **Check-in**: {ci}\n"));
    }
    out.push_str(&format!(
        "- **Completed**: {} task(s) · **Logged**: {}\n\n",
        review.completed_tasks.len(),
        format_minutes(review.total_minutes)
    ));

    out.push_str("## Completed\n\n");
    if review.completed_tasks.is_empty() {
        out.push_str("_No tasks completed yet._\n\n");
    } else {
        for task in &review.completed_tasks {
            out.push_str(&format!(
                "- [x] **{}** {} ({})\n",
                task.id,
                task.title,
                task.priority.as_str()
            ));
        }
        out.push('\n');
    }

    if !review.started_tasks.is_empty() {
        out.push_str("## In Progress\n\n");
        for task in &review.started_tasks {
            out.push_str(&format!(
                "- [ ] **{}** {} ({})\n",
                task.id,
                task.title,
                task.priority.as_str()
            ));
        }
        out.push('\n');
    }

    out.push_str("## Worklogs & Checkpoints\n\n");
    let logs: Vec<_> = review
        .worklogs
        .iter()
        .filter(|w| w.kind != WorklogKind::Checkin)
        .collect();
    if logs.is_empty() {
        out.push_str("_No worklogs recorded._\n");
    } else {
        for log in logs {
            let task_tag = log
                .task_id
                .as_deref()
                .map(|id| format!("[{id}] "))
                .unwrap_or_default();
            let mins = log
                .minutes
                .map(|m| format!(" ({})", format_minutes(m)))
                .unwrap_or_default();
            out.push_str(&format!(
                "- **{}** {}{}{}\n",
                log.kind.as_str(),
                task_tag,
                log.text,
                mins
            ));
            for d in &log.meta.done {
                out.push_str(&format!("  - Done: {d}\n"));
            }
            for n in &log.meta.next {
                out.push_str(&format!("  - Next: {n}\n"));
            }
            for b in &log.meta.blockers {
                out.push_str(&format!("  - Blocker: {b}\n"));
            }
        }
    }

    out
}

pub fn render_weekly_markdown(summary: &WeeklySummary) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Weekly Report — {} to {}\n\n",
        summary.start_day, summary.end_day
    ));
    out.push_str(&format!(
        "- **Completed**: {} task(s)\n- **Logged Time**: {}\n- **Check-ins**: {}/7 days\n\n",
        summary.completed_tasks.len(),
        format_minutes(summary.total_minutes),
        summary.checkins_count
    ));

    out.push_str("## Objectives & Key Results\n\n");
    if summary.objectives.is_empty() {
        out.push_str("_No objectives defined._\n\n");
    } else {
        for obj in &summary.objectives {
            out.push_str(&format!(
                "### {} · {} ({}% — {})\n",
                obj.objective.id, obj.objective.title, obj.average_progress, obj.objective.quarter
            ));
            for kr in &obj.key_results {
                out.push_str(&format!(
                    "- **{}** {} — **{}%**{}\n",
                    kr.id,
                    kr.title,
                    kr.progress,
                    if kr.target.is_empty() {
                        String::new()
                    } else {
                        format!(" (target: {})", kr.target)
                    }
                ));
            }
            out.push('\n');
        }
    }

    out.push_str("## Completed Tasks\n\n");
    if summary.completed_tasks.is_empty() {
        out.push_str("_No completed tasks in this window._\n\n");
    } else {
        for task in &summary.completed_tasks {
            out.push_str(&format!(
                "- [x] **{}** {} ({})\n",
                task.id,
                task.title,
                task.priority.as_str()
            ));
        }
        out.push('\n');
    }

    out.push_str("## Daily Breakdown\n\n");
    out.push_str("| Day | Check-in | Done | Logged |\n|---|---|---:|---:|\n");
    for d in &summary.days {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            d.day,
            d.checkin.as_deref().unwrap_or("—"),
            d.completed,
            format_minutes(d.minutes)
        ));
    }

    out
}

pub fn build_task_context(store: &WorkStore, task_id: &str) -> Result<TaskContext> {
    let detail = store
        .get_task_detail(task_id)?
        .ok_or_else(|| anyhow!("task {task_id} not found"))?;
    let all_objectives = store.list_objectives()?;
    let objectives = all_objectives
        .into_iter()
        .filter(|o| detail.objective_ids.contains(&o.objective.id))
        .collect();
    let mut blockers = Vec::new();
    for bid in &detail.blocker_ids {
        if let Some(t) = store.get_task(bid)? {
            blockers.push(t);
        }
    }
    let mut blocking = Vec::new();
    for tid in &detail.blocking_ids {
        if let Some(t) = store.get_task(tid)? {
            blocking.push(t);
        }
    }

    Ok(TaskContext {
        task: detail.task,
        objectives,
        blockers,
        blocking,
        subtasks: detail.subtasks,
        recent_worklogs: detail.worklogs,
    })
}

pub fn render_task_context_markdown(ctx: &TaskContext) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {} — {}\n\n", ctx.task.id, ctx.task.title));
    out.push_str(&format!(
        "- **Status**: {} · **Priority**: {}",
        ctx.task.status.label(),
        ctx.task.priority.as_str()
    ));
    if let Some(due) = &ctx.task.due {
        out.push_str(&format!(" · **Due**: {due}"));
    }
    if let Some(mins) = ctx.task.estimate_minutes {
        out.push_str(&format!(" · **Est**: {}", format_minutes(mins)));
    }
    out.push('\n');
    if !ctx.task.tags.is_empty() {
        out.push_str(&format!(
            "- **Tags**: {}\n",
            ctx.task
                .tags
                .iter()
                .map(|t| format!("#{t}"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    if let Some(plugin) = &ctx.task.source_plugin {
        out.push_str(&format!(
            "- **Source**: {}{}{}\n",
            plugin,
            ctx.task
                .source_ref
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default(),
            ctx.task
                .source_url
                .as_deref()
                .map(|u| format!(" — {u}"))
                .unwrap_or_default()
        ));
    }
    out.push('\n');

    if !ctx.task.detail.trim().is_empty() {
        out.push_str("## Details\n\n");
        out.push_str(ctx.task.detail.trim());
        out.push_str("\n\n");
    }

    if !ctx.objectives.is_empty() {
        out.push_str("## Aligned Objectives\n\n");
        for o in &ctx.objectives {
            out.push_str(&format!(
                "- **{}** {} ({}% — {})\n",
                o.objective.id, o.objective.title, o.average_progress, o.objective.quarter
            ));
        }
        out.push('\n');
    }

    if !ctx.subtasks.is_empty() {
        out.push_str("## Subtasks\n\n");
        for st in &ctx.subtasks {
            out.push_str(&format!(
                "- [{}] {}\n",
                if st.done { "x" } else { " " },
                st.title
            ));
        }
        out.push('\n');
    }

    if !ctx.blockers.is_empty() {
        out.push_str("## Blocked By\n\n");
        for b in &ctx.blockers {
            out.push_str(&format!(
                "- **{}** [{}] {}\n",
                b.id,
                b.status.label(),
                b.title
            ));
        }
        out.push('\n');
    }

    if !ctx.blocking.is_empty() {
        out.push_str("## Blocks\n\n");
        for b in &ctx.blocking {
            out.push_str(&format!(
                "- **{}** [{}] {}\n",
                b.id,
                b.status.label(),
                b.title
            ));
        }
        out.push('\n');
    }

    if !ctx.recent_worklogs.is_empty() {
        out.push_str("## Recent Checkpoints & Logs\n\n");
        for log in &ctx.recent_worklogs {
            out.push_str(&format!(
                "- **{}** ({}) {}\n",
                log.day,
                log.kind.as_str(),
                log.text
            ));
            for d in &log.meta.done {
                out.push_str(&format!("  - Done: {d}\n"));
            }
            for n in &log.meta.next {
                out.push_str(&format!("  - Next: {n}\n"));
            }
            for b in &log.meta.blockers {
                out.push_str(&format!("  - Blocker: {b}\n"));
            }
        }
    }

    out
}

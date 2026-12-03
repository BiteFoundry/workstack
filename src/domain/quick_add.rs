//! Frictionless KR/EN quick-add shorthand parser.
//!
//! Supported inline tokens (optional, any order):
//! - `!P0` .. `!P3` (priority)
//! - `@오늘`, `@내일`, `@모레`, `@today`, `@tomorrow`, `@+3d`, `@월..일`, `@mon..sun`, `@YYYY-MM-DD` (due date)
//! - `~30m`, `~1h`, `~1.5h` (estimate minutes)
//! - `#tag` (tags)
//! - `^O-001` (objective alignment)
//!
//! Never refuses user text; unknown `@` tokens (such as email addresses `a@b.com`) stay intact in the title.

use chrono::{Datelike, Duration, NaiveDate, Weekday};

use crate::models::{NewTask, Priority};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedQuickAdd {
    pub title: String,
    pub priority: Option<Priority>,
    pub due: Option<String>,
    pub estimate_minutes: Option<i64>,
    pub tags: Vec<String>,
    pub objective_ids: Vec<String>,
}

impl ParsedQuickAdd {
    pub fn into_new_task(self) -> NewTask {
        NewTask {
            title: self.title,
            priority: self.priority,
            due: self.due,
            estimate_minutes: self.estimate_minutes,
            tags: self.tags,
            objective_ids: self.objective_ids,
            ..Default::default()
        }
    }

    pub fn preview_chips(&self) -> Vec<String> {
        let mut chips = Vec::new();
        if let Some(p) = self.priority {
            chips.push(p.as_str().to_string());
        }
        if let Some(due) = &self.due {
            chips.push(format!("due {due}"));
        }
        if let Some(mins) = self.estimate_minutes {
            chips.push(format_minutes(mins));
        }
        for obj in &self.objective_ids {
            chips.push(format!("goal {obj}"));
        }
        for tag in &self.tags {
            chips.push(format!("#{tag}"));
        }
        chips
    }
}

pub fn format_minutes(mins: i64) -> String {
    if mins <= 0 {
        return "0m".to_string();
    }
    if mins >= 60 {
        let h = mins / 60;
        let m = mins % 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    } else {
        format!("{mins}m")
    }
}

pub fn parse_quick_add(raw: &str, today: NaiveDate) -> ParsedQuickAdd {
    let mut parsed = ParsedQuickAdd::default();
    let mut title_parts: Vec<&str> = Vec::new();

    for token in raw.split_whitespace() {
        if let Some(rest) = token.strip_prefix('!') {
            if let Some(prio) = parse_priority_token(rest) {
                parsed.priority = Some(prio);
                continue;
            }
        }
        if let Some(rest) = token.strip_prefix('@') {
            if let Some(date) = parse_due_token(rest, today) {
                parsed.due = Some(date.format("%Y-%m-%d").to_string());
                continue;
            }
        }
        if let Some(rest) = token.strip_prefix('~') {
            if let Some(mins) = parse_estimate_token(rest) {
                parsed.estimate_minutes = Some(mins);
                continue;
            }
        }
        if let Some(rest) = token.strip_prefix('#') {
            let clean = rest.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ':'));
            if !clean.is_empty() && !clean.starts_with('#') {
                let tag = clean.to_lowercase();
                if !parsed.tags.contains(&tag) {
                    parsed.tags.push(tag);
                }
                continue;
            }
        }
        if let Some(rest) = token.strip_prefix('^') {
            let clean = rest.trim().to_ascii_uppercase();
            if is_objective_id(&clean) {
                if !parsed.objective_ids.contains(&clean) {
                    parsed.objective_ids.push(clean);
                }
                continue;
            }
        }
        title_parts.push(token);
    }

    parsed.title = title_parts.join(" ").trim().to_string();
    if parsed.title.is_empty() {
        parsed.title = raw.trim().to_string();
    }
    parsed
}

fn parse_priority_token(raw: &str) -> Option<Priority> {
    match raw.to_ascii_uppercase().as_str() {
        "P0" | "0" => Some(Priority::P0),
        "P1" | "1" => Some(Priority::P1),
        "P2" | "2" => Some(Priority::P2),
        "P3" | "3" => Some(Priority::P3),
        _ => None,
    }
}

fn is_objective_id(s: &str) -> bool {
    let Some(num) = s.strip_prefix("O-") else {
        return false;
    };
    !num.is_empty() && num.chars().all(|c| c.is_ascii_digit())
}

pub fn parse_due_token(raw: &str, today: NaiveDate) -> Option<NaiveDate> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(exact) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Some(exact);
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "today" | "오늘" => return Some(today),
        "tomorrow" | "tmr" | "내일" => return Some(today + Duration::days(1)),
        "모레" => return Some(today + Duration::days(2)),
        "글피" => return Some(today + Duration::days(3)),
        _ => {}
    }

    if let Some(delta_str) = lower.strip_prefix('+') {
        if let Some(days) = delta_str
            .strip_suffix('d')
            .or_else(|| delta_str.strip_suffix('일'))
            .and_then(|n| n.parse::<i64>().ok())
        {
            if (0..=3650).contains(&days) {
                return Some(today + Duration::days(days));
            }
        }
        if let Some(weeks) = delta_str
            .strip_suffix('w')
            .or_else(|| delta_str.strip_suffix('주'))
            .and_then(|n| n.parse::<i64>().ok())
        {
            if (0..=520).contains(&weeks) {
                return Some(today + Duration::days(weeks * 7));
            }
        }
    }

    let target_weekday = match lower.as_str() {
        "mon" | "monday" | "월" | "월요일" => Some(Weekday::Mon),
        "tue" | "tuesday" | "화" | "화요일" => Some(Weekday::Tue),
        "wed" | "wednesday" | "수" | "수요일" => Some(Weekday::Wed),
        "thu" | "thursday" | "목" | "목요일" => Some(Weekday::Thu),
        "fri" | "friday" | "금" | "금요일" => Some(Weekday::Fri),
        "sat" | "saturday" | "토" | "토요일" => Some(Weekday::Sat),
        "sun" | "sunday" | "일" | "일요일" => Some(Weekday::Sun),
        _ => None,
    }?;

    let today_num = today.weekday().num_days_from_monday() as i64;
    let target_num = target_weekday.num_days_from_monday() as i64;
    let mut diff = (target_num - today_num).rem_euclid(7);
    if diff == 0 {
        diff = 7;
    }
    Some(today + Duration::days(diff))
}

fn parse_estimate_token(raw: &str) -> Option<i64> {
    let lower = raw.trim().to_ascii_lowercase();
    if let Some(mins) = lower.strip_suffix('m').and_then(|s| s.parse::<i64>().ok()) {
        return (mins > 0).then_some(mins);
    }
    if let Some(hours) = lower.strip_suffix('h').and_then(|s| s.parse::<f64>().ok()) {
        let mins = (hours * 60.0).round() as i64;
        return (mins > 0).then_some(mins);
    }
    if let Some(mins) = lower.strip_suffix('분').and_then(|s| s.parse::<i64>().ok()) {
        return (mins > 0).then_some(mins);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_korean_and_english_shorthand() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(); // Thursday
        let parsed = parse_quick_add("Obsidian 블록 편집 QA !P1 @내일 #ux ~45m ^O-002", today);
        assert_eq!(parsed.title, "Obsidian 블록 편집 QA");
        assert_eq!(parsed.priority, Some(Priority::P1));
        assert_eq!(parsed.due.as_deref(), Some("2026-12-04"));
        assert_eq!(parsed.estimate_minutes, Some(45));
        assert_eq!(parsed.tags, vec!["ux"]);
        assert_eq!(parsed.objective_ids, vec!["O-002"]);

        let next_mon = parse_quick_add("Release check !p0 @월 ~1.5h", today);
        assert_eq!(next_mon.priority, Some(Priority::P0));
        assert_eq!(next_mon.due.as_deref(), Some("2026-12-07"));
        assert_eq!(next_mon.estimate_minutes, Some(90));
    }

    #[test]
    fn preserves_emails_tokens_and_plain_text_without_refusal() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let parsed = parse_quick_add("Reply to alice@corp.com about OAuth token bug @+3d", today);
        assert_eq!(
            parsed.title,
            "Reply to alice@corp.com about OAuth token bug"
        );
        assert_eq!(parsed.due.as_deref(), Some("2026-12-06"));
    }
}

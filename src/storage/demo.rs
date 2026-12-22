//! Realistic Korean + English knowledge-work demo workspace.
//!
//! Seeds 3 quarterly objectives with key results, 12 tasks across every status (overdue / today /
//! upcoming dates, `P0..P3`, tags, subtasks, one blocking dependency, plugin source links), five
//! days of check-ins and worklogs with a structured checkpoint, and 6 plugin inbox items so every
//! view has something meaningful to show on first launch.

use anyhow::{Context, Result};
use chrono::{Datelike, Duration, Local, NaiveDate, NaiveTime, SecondsFormat, TimeZone};

use super::WorkStore;
use crate::models::{CheckpointMeta, NewTask, Priority, PulledInboxItem, TaskStatus};

const PULL_ENGINE_DETAIL: &str = "## Goal
각 플러그인의 `--json` 출력을 **동시에** 가져와 Inbox에 upsert 합니다.

## Checklist
- [x] `tokio::task::JoinSet` 으로 병렬 실행
- [x] 타임아웃 시 muted 상태 기록
- [ ] 401 / 로그인 오류를 친절한 메시지로 표시

```rust
let reports = pull_all_into_store(&mut registry, &store, None).await.reports;
for report in &reports {
    println!(\"{}: {} new\", report.plugin_id, report.inserted);
}
```

Ref: [tokio JoinSet](https://docs.rs/tokio/latest/tokio/task/struct.JoinSet.html)
";

const ROADMAP_REPLY_DETAIL: &str = "## Context
김지현 님이 Q4 로드맵 리뷰 일정을 물어봤습니다. 어제까지 회신하기로 했어요.

- [ ] 목요일 15:00 가능 여부 회신
- [ ] 슬라이드 초안 링크 공유
- [ ] OKR 진행률 스냅샷 첨부

> Thread: [Outlook on the web](https://outlook.office.com/mail/inbox/id/AAMkADemo-q4-roadmap)
";

const BETA_NOTICE_DETAIL: &str = "## Draft
**WorkStack v0.1 베타 테스터를 모집합니다!**

- Focus / Board / Inbox / Review 4개 뷰
- Outlook · Teams · Linear · Obsidian 플러그인 Inbox
- 피드백 채널: `#workstack-beta`

신청: [Beta sign-up form](https://forms.office.com/r/workstack-beta)
";

const FLICKER_DETAIL: &str = "## Bug
Board 뷰에서 카드를 드래그할 때 Windows Terminal에서 화면이 깜빡입니다.

### Repro
1. `bitefoundry-workstack` → `2 Board`
2. 카드를 `Started` 컬럼으로 드래그
3. 마우스를 빠르게 움직이면 전체 redraw 발생

```rust
// candidate fix: throttle redraws while dragging
if drag.active && last_draw.elapsed() < Duration::from_millis(16) {
    return Ok(());
}
```

Linear: [LIN-142](https://linear.app/bitefoundry/issue/LIN-142)
";

const README_DETAIL: &str = "## Outline
- Install (`npm i -g @bitefoundry/workstack`, `cargo binstall`)
- Quick-add 문법: `!P1 @내일 ~30m #docs ^O-001`
- 플러그인 Inbox 설정 (`~/.config/bitefoundry-workstack/plugins/*.toml`)

- [ ] English Quick Start
- [ ] 한국어 Quick Start
- [ ] 스크린샷 4장 (Focus, Board, Inbox, Review)
";

const RELEASE_DETAIL: &str = "## Release checklist
- [ ] Pull engine (T-0001) 완료 후 진행
- [ ] `cargo nextest run --all-targets`
- [ ] Tag & GitHub Release
- [ ] npm 패키지 6종 publish

```sh
node scripts/sync-version.mjs --check
git tag v0.1.0 && git push origin v0.1.0
```
";

const REVIEW_TEMPLATE_DETAIL: &str = "## Weekly Review Template
- **Wins**: 이번 주 가장 의미 있었던 결과
- **Deep work**: 확보한 집중 블록 수와 시간
- **Next week**: 상위 3개 우선순위

Vault note: `Reviews/Weekly Review Template.md`
";

const THEME_DETAIL: &str = "## Done
- `bitefoundry-theme` 토큰으로 색상 통일
- Tokyo Night / Default 테마 스크린샷 비교 완료

See [bitefoundry-kit](https://github.com/BiteFoundry/bitefoundry-kit)
";

const CI_DETAIL: &str = "## CI matrix
| OS | Target |
|---|---|
| Windows | `x86_64-pc-windows-msvc` |
| macOS | `aarch64-apple-darwin` |
| Linux | `x86_64-unknown-linux-gnu` |

- [x] `cargo clippy --all-targets -- -D warnings`
- [x] `cargo nextest run`
";

const SEARCH_DETAIL: &str = "## Result
- 3글자 이상: FTS5 `trigram` 인덱스 사용
- 1~2글자 한글 (`회의`, `보고`): `LIKE` 폴백으로 정상 검색

```sql
SELECT entity_id FROM search_fts WHERE title LIKE '%회의%' ESCAPE '\\';
```
";

const ONE_ON_ONE_DETAIL: &str = "## Agenda
1. 지난 분기 회고 — 잘된 점 / 아쉬운 점
2. 커리어 목표: Tech Lead 트랙 논의
3. 다음 분기 OKR 초안 공유

- [ ] 성과 요약 1페이지 준비
";

/// Seeds the realistic demo workspace. No-op when the workspace already has tasks or objectives.
pub fn seed_demo_workspace(store: &WorkStore, today: NaiveDate) -> Result<()> {
    if !store.list_tasks(None)?.is_empty() || !store.list_objectives()?.is_empty() {
        return Ok(());
    }

    let day = |offset: i64| {
        (today + Duration::days(offset))
            .format("%Y-%m-%d")
            .to_string()
    };
    let quarter = format!("{}-Q{}", today.year(), today.month0() / 3 + 1);

    // --- Objectives & Key Results ---------------------------------------------------------
    let ship = seed_objective(
        store,
        &quarter,
        "Ship BiteFoundry WorkStack v0.1",
        &[
            ("Focus / Board / Inbox / Review 뷰 완성", "4 views", 85),
            ("Plugin inbox pull for all BiteFoundry apps", "9/9 apps", 70),
            ("README & 릴리스 노트 한/영 문서화", "2 docs", 40),
        ],
    )?;
    let ux = seed_objective(
        store,
        &quarter,
        "Unify Cross-App Terminal UX",
        &[
            ("공통 키맵 & 마우스 히트맵 적용", "9 apps", 60),
            ("Theme token parity across apps", "100% tokens", 45),
        ],
    )?;
    let rhythm = seed_objective(
        store,
        &quarter,
        "Weekly Deep Work Rhythm",
        &[
            ("주 10시간 이상 딥워크 블록 확보", "10h / week", 75),
            ("Daily check-in streak", "5/5 weekdays", 80),
            ("금요일 주간 회고 작성", "4 reviews", 35),
        ],
    )?;

    // --- Tasks ----------------------------------------------------------------------------
    let pull_engine = store.create_task(NewTask {
        title: "Plugin inbox pull 동시 실행 & 타임아웃 처리".into(),
        detail: PULL_ENGINE_DETAIL.into(),
        status: Some(TaskStatus::Started),
        priority: Some(Priority::P0),
        due: Some(day(0)),
        estimate_minutes: Some(120),
        tags: tags(&["rust", "plugins"]),
        objective_ids: vec![ship.clone()],
        ..Default::default()
    })?;
    let roadmap_reply = store.create_task(NewTask {
        title: "Reply to Outlook thread: Q4 roadmap review".into(),
        detail: ROADMAP_REPLY_DETAIL.into(),
        priority: Some(Priority::P1),
        due: Some(day(-1)),
        estimate_minutes: Some(20),
        tags: tags(&["email", "roadmap"]),
        source_plugin: Some("outlook".into()),
        source_ref: Some("AAMkADemo-q4-roadmap".into()),
        source_url: Some("https://outlook.office.com/mail/inbox/id/AAMkADemo-q4-roadmap".into()),
        ..Default::default()
    })?;
    let beta_notice = store.create_task(NewTask {
        title: "Teams 공지: v0.1 베타 테스터 모집".into(),
        detail: BETA_NOTICE_DETAIL.into(),
        priority: Some(Priority::P2),
        due: Some(day(2)),
        estimate_minutes: Some(30),
        tags: tags(&["comms", "release"]),
        objective_ids: vec![ship.clone()],
        source_plugin: Some("teams".into()),
        source_ref: Some("chat:19:beta-testers@thread.v2".into()),
        source_url: Some("https://teams.microsoft.com/l/chat/19:beta-testers@thread.v2/0".into()),
        ..Default::default()
    })?;
    let flicker = store.create_task(NewTask {
        title: "LIN-142 Fix board drag & drop flicker".into(),
        detail: FLICKER_DETAIL.into(),
        status: Some(TaskStatus::Started),
        priority: Some(Priority::P1),
        due: Some(day(1)),
        scheduled: Some(day(0)),
        estimate_minutes: Some(90),
        tags: tags(&["tui", "bug"]),
        objective_ids: vec![ux.clone()],
        source_plugin: Some("linear".into()),
        source_ref: Some("LIN-142".into()),
        source_url: Some("https://linear.app/bitefoundry/issue/LIN-142".into()),
        ..Default::default()
    })?;
    let readme = store.create_task(NewTask {
        title: "README 한/영 Quick Start 작성".into(),
        detail: README_DETAIL.into(),
        priority: Some(Priority::P2),
        due: Some(day(3)),
        estimate_minutes: Some(60),
        tags: tags(&["docs"]),
        objective_ids: vec![ship.clone()],
        ..Default::default()
    })?;
    let release = store.create_task(NewTask {
        title: "Cut v0.1.0 release & publish npm packages".into(),
        detail: RELEASE_DETAIL.into(),
        priority: Some(Priority::P0),
        due: Some(day(4)),
        estimate_minutes: Some(45),
        tags: tags(&["release"]),
        objective_ids: vec![ship.clone()],
        ..Default::default()
    })?;
    let review_template = store.create_task(NewTask {
        title: "Obsidian 주간 회고 템플릿 정리".into(),
        detail: REVIEW_TEMPLATE_DETAIL.into(),
        priority: Some(Priority::P3),
        due: Some(day(6)),
        estimate_minutes: Some(25),
        tags: tags(&["review", "obsidian"]),
        objective_ids: vec![rhythm.clone()],
        source_plugin: Some("obsidian".into()),
        source_ref: Some("Reviews/Weekly Review Template.md".into()),
        ..Default::default()
    })?;
    let theme = store.create_task(NewTask {
        title: "Unify theme tokens with bitefoundry-theme".into(),
        detail: THEME_DETAIL.into(),
        status: Some(TaskStatus::Done),
        priority: Some(Priority::P1),
        estimate_minutes: Some(120),
        tags: tags(&["theme", "tui"]),
        objective_ids: vec![ux.clone()],
        ..Default::default()
    })?;
    let ci = store.create_task(NewTask {
        title: "CI matrix: Windows / macOS / Linux".into(),
        detail: CI_DETAIL.into(),
        status: Some(TaskStatus::Done),
        priority: Some(Priority::P1),
        estimate_minutes: Some(60),
        tags: tags(&["ci"]),
        objective_ids: vec![ship.clone()],
        ..Default::default()
    })?;
    let search = store.create_task(NewTask {
        title: "FTS5 한국어 검색 LIKE 폴백 검증".into(),
        detail: SEARCH_DETAIL.into(),
        status: Some(TaskStatus::Done),
        priority: Some(Priority::P2),
        estimate_minutes: Some(90),
        tags: tags(&["search", "sqlite"]),
        objective_ids: vec![ship.clone()],
        ..Default::default()
    })?;
    let legacy_export = store.create_task(NewTask {
        title: "Legacy JSON export format".into(),
        detail: "Dropped in favor of Markdown weekly reports (`review --weekly --md`).".into(),
        status: Some(TaskStatus::Dropped),
        priority: Some(Priority::P3),
        tags: tags(&["export"]),
        ..Default::default()
    })?;
    let one_on_one = store.create_task(NewTask {
        title: "1:1 미팅 준비 — 커리어 대화 아젠다".into(),
        detail: ONE_ON_ONE_DETAIL.into(),
        priority: Some(Priority::P2),
        due: Some(day(1)),
        scheduled: Some(day(0)),
        estimate_minutes: Some(30),
        tags: tags(&["people", "1on1"]),
        objective_ids: vec![rhythm.clone()],
        ..Default::default()
    })?;

    // Release is cleanly blocked until the pull engine ships.
    store.add_dependency(&release.id, &pull_engine.id)?;

    seed_subtasks(
        store,
        &pull_engine.id,
        &[
            ("JoinSet 병렬 실행", true),
            ("타임아웃 시 muted 상태 기록", true),
            ("401 / 로그인 오류 친화 메시지", false),
        ],
    )?;
    seed_subtasks(
        store,
        &flicker.id,
        &[
            ("Reproduce on Windows Terminal", true),
            ("Throttle redraw during drag", false),
            ("Verify on macOS iTerm2", false),
        ],
    )?;
    seed_subtasks(
        store,
        &readme.id,
        &[
            ("English Quick Start", false),
            ("한국어 Quick Start", false),
        ],
    )?;
    seed_subtasks(
        store,
        &release.id,
        &[
            ("Changelog via git-cliff", false),
            ("npm publish dry-run", false),
        ],
    )?;

    // Realistic history: creation days and completion times in the past.
    let backdate = [
        (&pull_engine.id, -5, None),
        (&roadmap_reply.id, -3, None),
        (&beta_notice.id, -2, None),
        (&flicker.id, -4, None),
        (&readme.id, -1, None),
        (&release.id, -5, None),
        (&review_template.id, -6, None),
        (&theme.id, -6, Some((-1, "17:40"))),
        (&ci.id, -3, None),
        (&search.id, -4, Some((-2, "16:20"))),
        (&legacy_export.id, -6, None),
        (&one_on_one.id, 0, None),
    ];
    let seeded_updated_at = stamp(today, "12:00")?;
    for (id, created_offset, completed) in backdate {
        let created_at = stamp(today + Duration::days(created_offset), "09:30")?;
        let completed_at = completed
            .map(|(offset, hm)| stamp(today + Duration::days(offset), hm))
            .transpose()?;
        store.set_task_timestamps(id, &created_at, &seeded_updated_at, completed_at.as_deref())?;
    }

    // --- Check-ins, worklogs & checkpoint across the past 5 days ----------------------------
    let checkins = [
        (-4, "09:05"),
        (-3, "08:55"),
        (-2, "09:40"),
        (-1, "09:20"),
        (0, "09:15"),
    ];
    for (offset, time) in checkins {
        let entry = store.add_checkin(&day(offset), time)?;
        store.set_worklog_created_at(entry.id, &stamp(today + Duration::days(offset), time)?)?;
    }

    let worklogs: [(i64, &str, Option<&str>, i64, &str); 8] = [
        (
            -4,
            "11:10",
            Some(search.id.as_str()),
            90,
            "FTS5 trigram vs unicode61 비교 측정",
        ),
        (
            -3,
            "10:30",
            Some(ci.id.as_str()),
            60,
            "GitHub Actions matrix 초안 작성",
        ),
        (-3, "15:00", None, 30, "Weekly planning & inbox zero"),
        (
            -2,
            "10:15",
            Some(search.id.as_str()),
            45,
            "짧은 한글 쿼리 LIKE 폴백 테스트 추가",
        ),
        (
            -2,
            "14:20",
            Some(flicker.id.as_str()),
            50,
            "Drag flicker repro on Windows Terminal",
        ),
        (
            -1,
            "10:00",
            Some(theme.id.as_str()),
            120,
            "Theme token parity 적용 & 스크린샷",
        ),
        (
            -1,
            "16:30",
            Some(pull_engine.id.as_str()),
            40,
            "JoinSet 구조 스케치",
        ),
        (
            0,
            "09:30",
            Some(pull_engine.id.as_str()),
            75,
            "Timeout + kill_on_drop 처리",
        ),
    ];
    for (offset, time, task_id, minutes, text) in worklogs {
        let entry = store.add_worklog(&day(offset), task_id, Some(minutes), text)?;
        store.set_worklog_created_at(entry.id, &stamp(today + Duration::days(offset), time)?)?;
    }

    let checkpoint = store.add_checkpoint(
        &day(0),
        &pull_engine.id,
        "Pull engine 절반 완료 — 병렬 실행 & 타임아웃 OK",
        CheckpointMeta {
            done: vec![
                "JoinSet 기반 동시 pull 구현".into(),
                "Timeout 시 muted 상태 기록".into(),
            ],
            next: vec![
                "401 / 로그인 오류 친화 메시지".into(),
                "Inbox 뷰 플러그인 배지 연결".into(),
            ],
            blockers: vec!["Teams CLI 토큰 만료 시 오류 포맷 확인 필요".into()],
        },
    )?;
    store.set_worklog_created_at(checkpoint.id, &stamp(today, "10:45")?)?;

    // --- Unified plugin inbox ---------------------------------------------------------------
    let note = format!("Daily/{}.md", day(-2));
    store.upsert_plugin_inbox_items(&[
        inbox(
            "outlook",
            "AAMkADemo-okr-sync",
            Some("https://outlook.office.com/mail/inbox/id/AAMkADemo-okr-sync"),
            "Re: Q4 OKR 리뷰 일정 조율",
            "From 김지현 · 목요일 오후 3시 괜찮으신가요? 슬라이드 초안 첨부했습니다.",
        ),
        inbox(
            "outlook",
            "AAMkADemo-figma-invoice",
            Some("https://outlook.office.com/mail/inbox/id/AAMkADemo-figma-invoice"),
            "Invoice approval needed: Figma seats (Dec)",
            "From Finance Ops · Please approve 3 additional editor seats by Friday.",
        ),
        inbox(
            "teams",
            "chat:19:release-train@thread.v2",
            Some("https://teams.microsoft.com/l/chat/19:release-train@thread.v2/0"),
            "#release-train",
            "박서준: v0.1 freeze는 금요일 17:00입니다. 체크리스트 확인 부탁드려요 · 2 unread",
        ),
        inbox(
            "linear",
            "LIN-157",
            Some("https://linear.app/bitefoundry/issue/LIN-157"),
            "LIN-157 Inbox triage shortcut conflicts with search",
            "Assigned to you · Emma Park · `x` dismiss collides with search focus in Inbox view",
        ),
        inbox(
            "obsidian",
            &format!("{note}::주간 회고: 딥워크 블록 3개 이상 확보"),
            None,
            "주간 회고: 딥워크 블록 3개 이상 확보",
            &format!("Daily Note · {note}:14"),
        ),
        inbox(
            "atlassian",
            "OPS-88",
            Some("https://bitefoundry.atlassian.net/browse/OPS-88"),
            "OPS-88 Rotate staging API credentials",
            "Task · To Do · Priority High · Assigned to you",
        ),
    ])?;

    Ok(())
}

fn seed_objective(
    store: &WorkStore,
    quarter: &str,
    title: &str,
    key_results: &[(&str, &str, u8)],
) -> Result<String> {
    let objective = store.create_objective(quarter, title)?;
    for (kr_title, target, progress) in key_results {
        let kr = store.add_key_result(&objective.id, kr_title, target)?;
        store.set_kr_progress(&kr.id, *progress)?;
    }
    Ok(objective.id)
}

fn seed_subtasks(store: &WorkStore, task_id: &str, items: &[(&str, bool)]) -> Result<()> {
    for (title, done) in items {
        let subtask = store.add_subtask(task_id, title)?;
        if *done {
            store.set_subtask_done(subtask.id, true)?;
        }
    }
    Ok(())
}

fn tags(items: &[&str]) -> Vec<String> {
    items.iter().map(|t| (*t).to_string()).collect()
}

fn inbox(
    plugin_id: &str,
    source_ref: &str,
    source_url: Option<&str>,
    title: &str,
    summary: &str,
) -> PulledInboxItem {
    PulledInboxItem {
        plugin_id: plugin_id.into(),
        source_ref: source_ref.into(),
        source_url: source_url.map(str::to_string),
        title: title.into(),
        summary: summary.into(),
        activity: None,
    }
}

/// Local RFC 3339 timestamp for `day` at `hm` (`HH:MM`) with `day`'s own UTC offset, matching
/// `now_timestamp()`'s format. A wall time repeated by a DST fallback takes its earlier instant.
fn stamp(day: NaiveDate, hm: &str) -> Result<String> {
    let local = day.and_time(NaiveTime::parse_from_str(hm, "%H:%M")?);
    let at = Local
        .from_local_datetime(&local)
        .earliest()
        .with_context(|| format!("{local} does not exist in the local time zone"))?;
    Ok(at.to_rfc3339_opts(SecondsFormat::Secs, false))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::{
        domain::compute_focus_board,
        models::{InboxStatus, WorklogKind},
    };

    fn seeded() -> (WorkStore, NaiveDate) {
        let store = WorkStore::open_in_memory().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        seed_demo_workspace(&store, today).unwrap();
        (store, today)
    }

    #[test]
    fn stamp_uses_the_offset_of_its_own_day() {
        for (month, hm) in [(1, "09:30"), (7, "17:40")] {
            let day = NaiveDate::from_ymd_opt(2026, month, 15).unwrap();
            let stamped = stamp(day, hm).unwrap();
            assert!(stamped.starts_with(&format!("{day}T{hm}:00")), "{stamped}");
            // Read back in the local zone, the instant prints with the same wall time and offset.
            let instant = chrono::DateTime::parse_from_rfc3339(&stamped).unwrap();
            assert_eq!(
                instant
                    .with_timezone(&Local)
                    .to_rfc3339_opts(SecondsFormat::Secs, false),
                stamped
            );
        }
    }

    #[test]
    fn seeds_objectives_tasks_inbox_and_history() {
        let (store, today) = seeded();

        let objectives = store.list_objectives().unwrap();
        let ids: Vec<&str> = objectives.iter().map(|o| o.objective.id.as_str()).collect();
        assert_eq!(ids, ["O-001", "O-002", "O-003"]);
        assert_eq!(
            objectives[0].objective.title,
            "Ship BiteFoundry WorkStack v0.1"
        );
        assert_eq!(objectives[0].objective.quarter, "2026-Q4");
        for o in &objectives {
            assert!((2..=3).contains(&o.key_results.len()));
            assert!(o
                .key_results
                .iter()
                .all(|kr| (35..=85).contains(&kr.progress)));
        }

        let tasks = store.list_tasks(None).unwrap();
        assert_eq!(tasks.len(), 12);
        let statuses: HashSet<TaskStatus> = tasks.iter().map(|t| t.status).collect();
        assert_eq!(statuses.len(), 4);
        let plugins: HashSet<&str> = tasks
            .iter()
            .filter_map(|t| t.source_plugin.as_deref())
            .collect();
        assert_eq!(
            plugins,
            HashSet::from(["outlook", "teams", "linear", "obsidian"])
        );
        let priorities: HashSet<Priority> = tasks.iter().map(|t| t.priority).collect();
        assert_eq!(priorities.len(), 4);
        assert!(tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Done)
            .all(|t| t.completed_at.is_some()));

        let checkins: Vec<_> = store
            .list_worklogs_for_day("2026-12-03")
            .unwrap()
            .into_iter()
            .filter(|w| w.kind == WorklogKind::Checkin)
            .collect();
        assert_eq!(checkins.len(), 1);
        assert_eq!(checkins[0].text, "09:15");
        let week = store
            .list_worklogs_range("2026-11-29", "2026-12-03")
            .unwrap();
        let days: HashSet<&str> = week.iter().map(|w| w.day.as_str()).collect();
        assert_eq!(days.len(), 5);
        assert!(week
            .iter()
            .any(|w| w.kind == WorklogKind::Checkpoint && !w.meta.blockers.is_empty()));

        let inbox = store.list_inbox(None, false).unwrap();
        assert_eq!(inbox.len(), 6);
        assert!(inbox.iter().all(|i| i.status == InboxStatus::Inbox));
        let counts = store.inbox_counts_by_plugin().unwrap();
        for plugin in ["outlook", "teams", "linear", "obsidian", "atlassian"] {
            assert!(counts.get(plugin).copied().unwrap_or(0) >= 1, "{plugin}");
        }

        let board = compute_focus_board(&store, today).unwrap();
        assert_eq!(board.today_checkin.as_deref(), Some("09:15"));
        assert_eq!(board.blocked.len(), 1);
        assert_eq!(board.blocked[0].task.id, "T-0006");
        assert_eq!(board.blocked[0].open_blockers, vec!["T-0001"]);
        assert!(board
            .queue
            .iter()
            .any(|item| item.reason.contains("Overdue")));

        assert!(!store.search("회의", 10).unwrap().is_empty());
        assert!(!store.search("flicker", 10).unwrap().is_empty());
    }

    #[test]
    fn seeding_twice_is_a_no_op() {
        let (store, today) = seeded();
        seed_demo_workspace(&store, today).unwrap();
        assert_eq!(store.list_tasks(None).unwrap().len(), 12);
        assert_eq!(store.list_objectives().unwrap().len(), 3);
        assert_eq!(store.list_inbox(None, true).unwrap().len(), 6);
    }
}

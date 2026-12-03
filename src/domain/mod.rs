//! Pure domain logic: Focus ranking, Quick-Add shorthand parsing, and Reviews/Reports.

pub mod focus;
pub mod quick_add;
pub mod review;

pub use focus::compute_focus_board;
pub use quick_add::{parse_quick_add, ParsedQuickAdd};
pub use review::{
    build_day_review, build_task_context, build_weekly_summary, render_daily_markdown,
    render_task_context_markdown, render_weekly_markdown,
};

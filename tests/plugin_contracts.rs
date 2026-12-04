//! Contract tests for the 9 built-in plugin parsers.
//!
//! Each `tests/fixtures/plugins/<app>.json` is the JSON the sibling BiteFoundry CLI prints for the
//! built-in inbox command, shaped exactly like that app's serialized domain structs (e.g. teams
//! `ConversationSummary`, gdocs `DocSummary`, onenote `OnenotePageSummary`). A field rename on
//! either side fails here instead of silently emptying the inbox. Graph-shaped inputs stay covered
//! by the unit tests in `src/plugins/pull.rs` for custom manifests.

use std::{fs, path::Path};

use workstack_cli::{
    models::PulledInboxItem,
    plugins::{builtin_manifests, parse_plugin_json, PluginRegistry},
};

fn pull(app: &str) -> Vec<PulledInboxItem> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/plugins")
        .join(format!("{app}.json"));
    let raw = fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    parse_plugin_json(app, app, &raw).unwrap_or_else(|err| panic!("{app}: {err:#}"))
}

fn assert_contains(haystack: &str, needles: &[&str]) {
    for needle in needles {
        assert!(haystack.contains(needle), "{needle:?} not in {haystack:?}");
    }
}

#[test]
fn every_builtin_fixture_yields_readable_items() {
    let manifests = builtin_manifests();
    assert_eq!(manifests.len(), 9);
    for manifest in &manifests {
        let app = manifest.id.as_str();
        let items = pull(app);
        assert!(!items.is_empty(), "{app}: no items parsed");
        let reads = manifest
            .inbox
            .as_ref()
            .is_some_and(|inbox| inbox.read_item.is_some());
        for item in &items {
            assert_eq!(item.plugin_id, app);
            assert!(!item.source_ref.is_empty(), "{app}: {item:?}");
            assert!(!item.title.is_empty(), "{app}: {item:?}");
            assert_ne!(
                item.title, item.source_ref,
                "{app}: title fell back to the ref"
            );
            assert!(!item.summary.is_empty(), "{app}: {item:?}");
            if reads {
                assert!(
                    PluginRegistry::read_item_command(manifest, &item.source_ref).is_some(),
                    "{app}: Reader rejects ref {:?}",
                    item.source_ref
                );
            }
        }
    }
}

#[test]
fn outlook_full_mail_list() {
    let items = pull("outlook");
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0].source_ref, "AAMkAGI2THVSAAA=");
    assert_eq!(items[0].title, "Q4 roadmap review");
    assert_contains(&items[0].summary, &["Kim Jihyun", "Can we meet Thursday"]);
    assert!(items[0]
        .source_url
        .as_deref()
        .is_some_and(|url| url.starts_with("https://outlook.office365.com/owa/?ItemID=")));

    assert_eq!(items[1].title, "(no subject)");
    assert_contains(
        &items[1].summary,
        &["noreply@build.example.com", "Nightly build #4821"],
    );
}

#[test]
fn teams_chats_use_conv_key_and_last_message_fields() {
    let items = pull("teams");
    assert_eq!(items.len(), 2, "read chats are skipped: {items:?}");

    assert_eq!(items[0].source_ref, "chat:19:release-sync-4f2a@thread.v2");
    assert_eq!(items[0].title, "Release sync");
    assert_contains(
        &items[0].summary,
        &["Alex Park", "3 unread", "Beta notice & timeline"],
    );
    assert!(items[0].source_url.is_some());
    assert_eq!(items[0].activity.as_deref(), Some("1764748800000"));

    assert_eq!(
        items[1].source_ref,
        "chat:19:8a1f-mina_2b7c-alex@unq.gbl.spaces"
    );
    assert_eq!(items[1].title, "Mina Choi");
    assert_contains(&items[1].summary, &["Mina Choi", "ping"]);
    assert!(items[1].source_url.is_none());
    assert_eq!(items[1].activity.as_deref(), Some("1764750600000"));

    let teams = builtin_manifests()
        .into_iter()
        .find(|m| m.id == "teams")
        .expect("built-in teams");
    let (_, args) = PluginRegistry::read_item_command(&teams, &items[0].source_ref).expect("read");
    assert_eq!(
        args,
        [
            "read",
            "chat:19:release-sync-4f2a@thread.v2",
            "--cached",
            "--limit",
            "20"
        ]
    );
}

#[test]
fn linear_notifications_cover_issue_and_subject_rows() {
    let items = pull("linear");
    assert_eq!(items.len(), 2, "{items:?}");

    assert_eq!(items[0].source_ref, "ENG-142");
    assert_eq!(
        items[0].title,
        "ENG-142 Fix flicker when resizing the board"
    );
    assert_contains(&items[0].summary, &["Assigned to you", "Mina Choi"]);
    assert_eq!(
        items[0].activity.as_deref(),
        Some("4b1c8e2a-6f0d-4c39-9a51-2e7d5c0b9f11")
    );

    assert_eq!(items[1].source_ref, "9d2e7f40-1a3b-4c5d-8e6f-7a8b9c0d1e2f");
    assert_eq!(items[1].title, "Delta sync design");
    assert_contains(&items[1].summary, &["Document mention", "Alex Park"]);
    assert_eq!(
        items[1].source_url.as_deref(),
        Some("https://linear.app/acme/document/delta-sync-design-3f9a")
    );
}

#[test]
fn atlassian_issues_skip_done_status_category() {
    let items = pull("atlassian");
    assert_eq!(items.len(), 1, "Done issues are skipped: {items:?}");
    assert_eq!(items[0].source_ref, "OPS-7");
    assert_eq!(items[0].title, "OPS-7 Rotate staging keys");
    assert_contains(&items[0].summary, &["In Progress", "High"]);
    assert_eq!(
        items[0].source_url.as_deref(),
        Some("https://acme.atlassian.net/browse/OPS-7")
    );
}

#[test]
fn obsidian_open_tasks_keep_path_and_line() {
    let items = pull("obsidian");
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(
        items[0].source_ref,
        "Projects/WorkStack.md::Draft weekly template"
    );
    assert_eq!(items[0].title, "Draft weekly template");
    assert_eq!(items[0].summary, "Projects/WorkStack.md:12");
    assert!(items[0].source_url.is_none());
    assert_eq!(items[1].summary, "Daily/2026-12-03.md:4");
}

#[test]
fn notion_pages_list() {
    let items = pull("notion");
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0].source_ref, "1f2e3d4c-5b6a-4798-8a9b-0c1d2e3f4a5b");
    assert_eq!(items[0].title, "Weekly notes");
    assert_contains(&items[0].summary, &["Kim Jihyun", "edited "]);
    assert_eq!(
        items[0].source_url.as_deref(),
        Some("https://www.notion.so/Weekly-notes-1f2e3d4c5b6a47988a9b0c1d2e3f4a5b")
    );
    assert!(
        items[1].summary.starts_with("edited "),
        "{}",
        items[1].summary
    );
}

#[test]
fn gdocs_docs_wrapper_uses_doc_id_and_owner_names() {
    let items = pull("gdocs");
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(
        items[0].source_ref,
        "1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcdEF"
    );
    assert_eq!(items[0].title, "Q4 OKR draft");
    assert!(
        items[0].summary.starts_with("Doc · Kim Jihyun · edited "),
        "{}",
        items[0].summary
    );
    assert!(items[0]
        .source_url
        .as_deref()
        .is_some_and(|url| url.starts_with("https://docs.google.com/document/d/1AbCd")));
    assert_eq!(items[1].summary, "Doc · alex.park@example.com");
}

#[test]
fn onenote_pages_use_scoped_page_key() {
    let items = pull("onenote");
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(
        items[0].source_ref,
        "group:2f8e0c1a-7d3b-4e9f-a6c5-1b0d9e8f7a6c|1-page-weekly-sync"
    );
    assert_eq!(items[0].title, "Weekly product sync");
    assert_contains(
        &items[0].summary,
        &[
            "Work › Meetings",
            "edited ",
            "Decisions: ship v0.2.0 Friday",
        ],
    );
    assert!(items[0].source_url.is_some());

    assert!(items[1].source_ref.ends_with("|1-page-retro"));
    assert!(items[1].source_url.is_none());
}

#[test]
fn sharepoint_drives_bare_array() {
    let items = pull("sharepoint");
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(
        items[0].source_ref,
        "b!Xk3qLp0aT0-9mB2cD4eF6gH8iJ0kL2mN4oP6qR8sT0uV2wX4yZ6"
    );
    assert_eq!(items[0].title, "Documents");
    assert_eq!(
        items[0].summary,
        "Document library · Product Team · Product Team Owners"
    );
    assert_eq!(
        items[0].source_url.as_deref(),
        Some("https://acme.sharepoint.com/sites/product/Shared%20Documents")
    );
    assert_eq!(items[1].summary, "Business · Alex Park");
}

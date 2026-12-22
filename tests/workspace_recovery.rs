use std::{fs, path::Path, process::Command};

use bitefoundry_mcp::McpHandler;
use serde_json::{json, Value};
use workstack_cli::{config::AppConfig, mcp::WorkstackMcpHandler, storage::WorkStore};

fn cli(root: &Path, args: &[&str], success: bool) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_bitefoundry-workstack"))
        .env("WORKSTACK_CONFIG_DIR", root)
        .env("WORKSTACK_DATA_DIR", root)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.success(), success, "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn repair_requires_an_unambiguous_corrupt_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = root.join("workspaces/personal.db");
    let repair = ["doctor", "--repair"];
    cli(root, &repair, false);
    cli(root, &["--demo", "doctor", "--repair"], false);
    assert!(!db.exists());
    cli(root, &["focus"], true);
    let bytes = fs::read(&db).unwrap();
    cli(root, &repair, false);
    assert_eq!(fs::read(&db).unwrap(), bytes);
    assert_eq!(fs::read_dir(root.join("workspaces")).unwrap().count(), 1);
    fs::write(&db, b"broken").unwrap();
    let locked = fs::File::open(&db).unwrap();
    locked.try_lock().unwrap();
    cli(root, &repair, false);
    drop(locked);
    assert_eq!(fs::read_dir(root.join("workspaces")).unwrap().count(), 1);
    fs::write(root.join("config.toml"), "[").unwrap();
    cli(root, &repair, false);
    assert_eq!(fs::read(&db).unwrap(), b"broken");
    cli(root, &["-w", "personal", "doctor", "--repair"], true);
}

#[test]
fn repair_backs_up_the_whole_set_before_resetting() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("config.toml"), "active_workspace = 'My Team'").unwrap();
    let workspaces = root.join("workspaces");
    fs::create_dir(&workspaces).unwrap();
    let files = ["", "-wal", "-shm", "-journal"];
    for suffix in files {
        fs::write(
            workspaces.join(format!("my-team.db{suffix}")),
            format!("broken{suffix}"),
        )
        .unwrap();
    }
    let hint = "bitefoundry-workstack -w my-team doctor --repair";
    assert!(cli(root, &["focus"], false).to_string().contains(hint));
    assert!(cli(root, &["doctor"], false)["database"]["hint"]
        .as_str()
        .unwrap()
        .contains(hint));
    let result = cli(root, &["doctor", "--repair"], true);
    assert_eq!(result["created_empty"], true);
    let backup = result["backup"].as_str().unwrap();
    assert!(backup.contains("my-team.db.corrupt-"));
    for suffix in files {
        assert_eq!(
            fs::read_to_string(format!("{backup}{suffix}")).unwrap(),
            format!("broken{suffix}")
        );
    }
    cli(root, &["focus"], true);
    assert_eq!(cli(root, &["doctor"], true)["database"]["status"], "ok");
}

#[cfg(windows)]
#[test]
fn blocked_main_removal_restores_sidecars_and_focus_still_fails() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let workspaces = root.join("workspaces");
    fs::create_dir(&workspaces).unwrap();
    let db = workspaces.join("personal.db");
    let wal = workspaces.join("personal.db-wal");
    fs::write(&db, "broken").unwrap();
    fs::write(&wal, "preserve").unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&db)
        .unwrap();
    assert!(cli(root, &["doctor", "--repair"], false)
        .to_string()
        .contains("Cannot remove"));
    drop(lock);
    assert_eq!(fs::read_to_string(&wal).unwrap(), "preserve");
    assert!(cli(root, &["focus"], false)
        .to_string()
        .contains("doctor --repair"));
    assert_eq!(fs::read_to_string(&db).unwrap(), "broken");
}

#[tokio::test]
async fn count_failure_keeps_cli_and_mcp_pull_reports() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("workspaces")).unwrap();
    let path = root.join("workspaces/personal.db");
    let store = WorkStore::open(&path).unwrap();
    store.add_manual_inbox("bad plugin id", "", None).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE inbox_items SET plugin_id = x'ff'", [])
        .unwrap();
    assert!(store.inbox_counts_by_plugin().is_err());
    let mut cfg = AppConfig::default();
    cfg.set_plugin_enabled("outlook", false);
    fs::write(root.join("config.toml"), toml::to_string(&cfg).unwrap()).unwrap();
    let mcp = WorkstackMcpHandler::new(store, cfg)
        .call_tool("inbox_pull", json!({"plugin_id":"outlook"}))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    let cli = cli(root, &["inbox", "pull", "outlook"], true);
    assert_eq!(mcp["inbox_counts"], Value::Null);
    assert_eq!(cli["new_items"], Value::Null);
    for result in [mcp, cli] {
        assert_eq!(result["reports"][0]["plugin_id"], "outlook");
        assert!(result["warnings"][0]
            .as_str()
            .unwrap()
            .contains("counts unavailable"));
    }
}

use std::{fs, process::Command};

use axum::{body::Body, http::Request};
use bitefoundry_mcp::McpHandler;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use workstack_cli::{
    config::AppConfig, mcp::WorkstackMcpHandler, serve::raw_http_router, storage::WorkStore,
};

#[tokio::test]
async fn malformed_manifest_is_reported_across_plugin_interfaces() {
    // This integration test has its own process and plugin directory.
    let root = tempfile::tempdir().unwrap();
    std::env::set_var("WORKSTACK_CONFIG_DIR", root.path());
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins).unwrap();
    let store = WorkStore::open_in_memory().unwrap();
    let handler = WorkstackMcpHandler::new(store.clone(), AppConfig::default());
    let router = raw_http_router(store, AppConfig::default());

    for malformed in [false, true] {
        if malformed {
            fs::write(plugins.join("broken.toml"), "id = [").unwrap();
        }
        let mcp = handler.call_tool("plugins_list", json!({})).await.unwrap();
        let req = Request::get("/api/v1/plugins").body(Body::empty()).unwrap();
        let response = router.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), 200);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let http: Value = serde_json::from_slice(&bytes).unwrap();
        for body in [mcp.structured_content.unwrap(), http] {
            assert!(body["plugins"].is_array());
            if malformed {
                assert!(body["warnings"][0]
                    .as_str()
                    .unwrap()
                    .contains("broken.toml"));
            } else {
                assert!(body.get("warnings").is_none());
            }
        }
    }

    let cli = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_bitefoundry-workstack"))
            .args(args)
            .env("WORKSTACK_DATA_DIR", root.path().join("data"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    let list = cli(&["plugins", "list", "--json"]);
    assert!(serde_json::from_slice::<Value>(&list.stdout)
        .unwrap()
        .is_array());
    assert!(String::from_utf8_lossy(&list.stderr).contains("broken.toml"));
    let doctor: Value = serde_json::from_slice(&cli(&["doctor", "--json"]).stdout).unwrap();
    assert!(doctor["plugins"]["warnings"][0]
        .as_str()
        .unwrap()
        .contains("broken.toml"));
    assert!(String::from_utf8_lossy(&cli(&["plugins", "list"]).stderr).contains("broken.toml"));
    let text = cli(&["doctor"]);
    assert!(String::from_utf8_lossy(&text.stdout)
        .lines()
        .any(|line| line.starts_with("  Plugin warn:  ") && line.contains("broken.toml")));
}

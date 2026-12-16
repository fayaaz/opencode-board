//! Host bridge foundation: the board container is a pure control plane.
//!
//! Direct host git (and, in later phases, filesystem) access moves behind a
//! `HostBridge` selected by configuration. In `Opencode` mode a git operation
//! is dispatched to a host OpenCode session and reported back through a new
//! authenticated per-run one-shot callback (`POST
//! /api/host-operations/{run_id}/complete`), mirroring the existing workflow
//! command pattern. `Config::for_test` keeps using the local bridge so the
//! existing test suite keeps running against real temp directories.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::json;
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-host-bridge-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn send(app: axum::Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec();
    (status, bytes)
}

#[tokio::test]
async fn host_operation_callback_requires_bearer_auth() {
    let db_url = temp_database_url();
    let app = build_app(Config::for_test(&db_url))
        .await
        .expect("build app");

    // No Authorization header: the per-run callback must reject the request
    // before looking at the run id at all.
    let request = Request::builder()
        .method("POST")
        .uri("/api/host-operations/some-run/complete")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({}).to_string()))
        .expect("request");

    let (status, body) = send(app, request).await;
    let body = String::from_utf8_lossy(&body);
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "host operation callback without a bearer token must be 401, got {status}: {body}"
    );
}

#[test]
fn board_source_uses_host_bridge_module_for_git() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let lib_source =
        std::fs::read_to_string(format!("{manifest_dir}/src/lib.rs")).expect("read src/lib.rs");
    let host_bridge_path = format!("{manifest_dir}/src/host_bridge.rs");

    assert!(
        std::path::Path::new(&host_bridge_path).exists(),
        "src/host_bridge.rs must exist and own direct host git/filesystem access"
    );

    for forbidden in [
        "tokio::process::Command",
        "Command::new(\"git\")",
        "async fn run_git(",
    ] {
        assert!(
            !lib_source.contains(forbidden),
            "src/lib.rs must route host git through the host bridge, but still contains `{forbidden}`"
        );
    }
}

#[test]
fn production_wires_opencode_host_bridge_and_plugin_operation_tool() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let lib_source =
        std::fs::read_to_string(format!("{manifest_dir}/src/lib.rs")).expect("read src/lib.rs");
    let main_source =
        std::fs::read_to_string(format!("{manifest_dir}/src/main.rs")).expect("read src/main.rs");
    let tools_source = std::fs::read_to_string(format!("{manifest_dir}/plugin/src/tools.ts"))
        .expect("read plugin/src/tools.ts");

    assert!(
        lib_source.contains("pub enum HostBridgeMode"),
        "src/lib.rs must declare the public HostBridgeMode enum"
    );
    assert!(
        lib_source.contains("host_bridge"),
        "src/lib.rs must have an AppState/config host_bridge field"
    );
    let for_test_source = lib_source
        .split_once("pub fn for_test")
        .map(|(_, rest)| rest)
        .expect("src/lib.rs must define Config::for_test");
    assert!(
        for_test_source
            .split_once("pub fn ")
            .map(|(block, _)| block)
            .unwrap_or(for_test_source)
            .contains("HostBridgeMode::Local"),
        "Config::for_test must default to HostBridgeMode::Local"
    );
    assert!(
        main_source.contains("HostBridgeMode::Opencode"),
        "src/main.rs must wire the production Opencode host bridge"
    );
    assert!(
        lib_source.contains("host-operation"),
        "src/lib.rs must wire the board-host-operation prompt block"
    );
    assert!(
        tools_source.contains("board_run_host_operation"),
        "plugin/src/tools.ts must expose the native board_run_host_operation tool"
    );
}

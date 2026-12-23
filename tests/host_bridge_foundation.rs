//! Host bridge foundation: the board container is a pure control plane.
//!
//! Direct host git and filesystem access moves behind a `HostBridge` selected
//! by configuration. In `Opencode` mode each fixed deterministic operation is
//! dispatched through the host OpenCode session shell API as `board host-op
//! <operation> --args-json ...` and its structured JSON envelope is parsed
//! from the shell message. There is no model prompt, plugin callback tool or
//! `/api/host-operations/{run_id}/complete` route. `Config::for_test` keeps
//! using the local bridge so the existing test suite keeps running against
//! real temp directories.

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
async fn host_operation_callback_route_is_removed() {
    let db_url = temp_database_url();
    let app = build_app(Config::for_test(&db_url))
        .await
        .expect("build app");

    // The old one-shot callback route is gone entirely: no auth gate, no
    // token, no result storage. Host operations now report through the session
    // shell message instead.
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
        StatusCode::NOT_FOUND,
        "host operation callback route must be removed (404), got {status}: {body}"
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
fn host_project_probe_cli_reports_host_facts_without_allowlist_fields() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let project =
        std::env::temp_dir().join(format!("opencode-board-host-op-probe-{}", Uuid::new_v4()));
    std::fs::create_dir_all(project.join(".git")).expect("temp project should be creatable");
    let canonical = std::fs::canonicalize(&project).expect("temp project should canonicalize");

    let output = std::process::Command::new("python3")
        .arg(format!("{manifest_dir}/tools/board"))
        .args([
            "host-op",
            "project.probe",
            "--args-json",
            &json!({ "path": canonical.display().to_string() }).to_string(),
        ])
        .output()
        .expect("python3 tools/board host-op should run");
    assert!(
        output.status.success(),
        "host-op project.probe should succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("host-op should print a JSON envelope");
    assert_eq!(envelope["ok"], json!(true), "envelope: {envelope}");
    let result = &envelope["result"];
    assert_eq!(
        result["canonical"],
        json!(canonical.display().to_string()),
        "project.probe canonical path: {result}"
    );
    assert_eq!(
        result["exists"],
        json!(true),
        "project.probe exists: {result}"
    );
    assert_eq!(
        result["is_dir"],
        json!(true),
        "project.probe is_dir: {result}"
    );
    assert_eq!(
        result["is_git"],
        json!(true),
        "project.probe is_git: {result}"
    );
    assert!(
        result.get("under_root").is_none() && result.get("roots").is_none(),
        "project.probe must not report roots/under_root, got: {result}"
    );
}

#[test]
fn production_wires_opencode_host_bridge_and_session_shell_operations() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let lib_source =
        std::fs::read_to_string(format!("{manifest_dir}/src/lib.rs")).expect("read src/lib.rs");
    let main_source =
        std::fs::read_to_string(format!("{manifest_dir}/src/main.rs")).expect("read src/main.rs");
    let tools_source = std::fs::read_to_string(format!("{manifest_dir}/plugin/src/tools.ts"))
        .expect("read plugin/src/tools.ts");
    let cli_source =
        std::fs::read_to_string(format!("{manifest_dir}/tools/board")).expect("read tools/board");
    let host_bridge_source = std::fs::read_to_string(format!("{manifest_dir}/src/host_bridge.rs"))
        .expect("read src/host_bridge.rs");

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

    // Deterministic host operations run as a shell command in a host OpenCode
    // session; the board parses a structured JSON envelope from that shell
    // message. No model prompt/plugin callback path may remain.
    for needle in [
        "board host-op",
        "parse_host_operation_shell_envelope",
        "run_host_operation_via_shell",
        "\"command\": built_command",
    ] {
        assert!(
            lib_source.contains(needle),
            "src/lib.rs must implement session-shell host operations (`{needle}`)"
        );
    }
    for stale in [
        "board_run_host_operation",
        "```board-host-operation",
        "host_operation_prompt",
        "run_host_operation_command",
    ] {
        assert!(
            !lib_source.contains(stale),
            "src/lib.rs must not contain the removed prompt/callback host-operation path (`{stale}`)"
        );
    }
    assert!(
        host_bridge_source.contains("run_host_operation_via_shell"),
        "src/host_bridge.rs must dispatch fixed operations through the session shell runner"
    );
    assert!(
        !host_bridge_source.contains("board-host-operation"),
        "src/host_bridge.rs must not emit a prompt block for host operations"
    );
    assert!(
        !tools_source.contains("board_run_host_operation"),
        "plugin/src/tools.ts must no longer expose the removed host-operation prompt tool"
    );
    assert!(
        cli_source.contains("host-op")
            && cli_source.contains("--args-json")
            && cli_source.contains("\"ok\": True"),
        "tools/board must implement `board host-op` printing a structured JSON envelope"
    );
}

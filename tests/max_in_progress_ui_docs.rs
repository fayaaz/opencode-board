//! RED-phase static-contract tests for the per-project
//! `ticket_start.max_in_progress` project-settings UI and docs.
//!
//! Pins the frontend contract in the embedded static assets (GET `/`,
//! GET `/app.js`) and the documentation in README.md / AGENTS.md. No
//! production code is changed by this file; the implementation must make
//! these assertions pass.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::path::PathBuf;
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-max-in-progress-ui-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

/// GET without any auth cookie.
async fn get_text(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn get_ok_text(app: Router, uri: &str) -> String {
    let (status, _headers, body) = get_text(app, uri).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET {uri} should be 200 unauthenticated, got status {status}, body: {body}"
    );
    body
}

fn repo_file(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{} should be readable: {err}", path.display()))
}

#[tokio::test]
async fn max_in_progress_ui_contract_present() {
    let app = test_app().await;
    let index_body = get_ok_text(app.clone(), "/").await;
    let app_js_body = get_ok_text(app, "/app.js").await;

    let id = r#"id="project-ticket-max-in-progress""#;
    assert!(
        index_body.contains(id),
        "project settings form (GET /) must contain {id} (a number input for the \
         project-wide In Progress cap in the Ticket start section), GET / is {} chars",
        index_body.chars().count()
    );
    let id_pos = index_body.find(id).expect("id present");
    let window_start = id_pos.saturating_sub(250);
    let window_end = (id_pos + 250).min(index_body.len());
    let window = &index_body[window_start..window_end].to_lowercase();
    assert!(
        window.contains("<input") && window.contains(r#"type="number""#),
        "project-ticket-max-in-progress control should be a number <input>, context: {window}"
    );

    let mut missing: Vec<&str> = Vec::new();
    for needle in [
        "project-ticket-max-in-progress",
        "max_in_progress",
        "loadProjectSettings",
        "saveProjectSettings",
    ] {
        if !app_js_body.contains(needle) {
            missing.push(needle);
        }
    }
    assert!(
        missing.is_empty(),
        "GET /app.js is missing {} contract needle(s): {missing:?}",
        missing.len()
    );

    // Load + save wiring: max_in_progress must appear near both functions.
    let load_pos = app_js_body
        .find("async function loadProjectSettings")
        .or_else(|| app_js_body.find("function loadProjectSettings"))
        .or_else(|| app_js_body.find("loadProjectSettings"))
        .expect("loadProjectSettings present");
    let save_pos = app_js_body
        .find("async function saveProjectSettings")
        .or_else(|| app_js_body.find("function saveProjectSettings"))
        .or_else(|| app_js_body.find("saveProjectSettings"))
        .expect("saveProjectSettings present");
    let field_positions: Vec<usize> = app_js_body
        .match_indices("max_in_progress")
        .map(|(i, _)| i)
        .collect();
    assert!(
        field_positions
            .iter()
            .any(|p| (*p as isize - load_pos as isize).abs() < 4000),
        "app.js should load max_in_progress in/near loadProjectSettings \
         (positions: {field_positions:?}, load_pos={load_pos})"
    );
    assert!(
        field_positions
            .iter()
            .any(|p| (*p as isize - save_pos as isize).abs() < 4000),
        "app.js should save max_in_progress in/near saveProjectSettings \
         (positions: {field_positions:?}, save_pos={save_pos})"
    );
}

#[test]
fn docs_mention_max_in_progress_setting() {
    let readme = repo_file("README.md");
    assert!(
        readme.contains("max_in_progress"),
        "README.md must document the ticket_start.max_in_progress setting"
    );
    let agents = repo_file("AGENTS.md");
    assert!(
        agents.contains("max_in_progress"),
        "AGENTS.md must document the ticket_start.max_in_progress setting"
    );
}

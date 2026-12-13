//! Static-contract tests for the Agents-tab Edit button.
//!
//! Contract:
//! - Every custom agent rendered in the Agents panel has an "Edit" button
//!   (class `agent-edit-btn`) that prepares an in-place edit:
//!   `startAgentEdit(agent)` pre-fills the create-agent form with the
//!   agent's current settings (slug shown but immutable/disabled in edit
//!   mode, description, provider, model, variant, system, permission
//!   preset, color, max_concurrent, tags, enabled) so the user can change
//!   e.g. the model before saving.
//! - While editing, the form submits via
//!   `PATCH /api/projects/{id}/agents/{editingAgentId}` (same id, no copy);
//!   a cancel control clears edit mode back to plain create.
//! - The form title/submit switch to "Edit agent" / "Save changes".
//! - Clone behaviour is unchanged (still POSTs to `.../clone`).
//! - `static/index.html` provides the hooks the JS toggles:
//!   `agent-form-title`, `agent-form-submit-btn`, `agent-edit-source`,
//!   `agent-edit-cancel-btn`, `agent-enabled`.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-agent-edit-ui-{}.sqlite",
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
    let response = app
        .oneshot(request)
        .await
        .expect("service should respond");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    (status, headers, String::from_utf8_lossy(&bytes).into_owned())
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

/// Assert `body` contains every needle, reporting all missing ones at once
/// (so a RED failure lists exactly which substrings are absent today).
fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{uri} should contain all of {needles:?}; missing: {missing:?} \
         (body is {} chars)",
        body.chars().count()
    );
}

// ---------------------------------------------------------------------------
// 1. app.js: Edit button + edit-mode plumbing on the create agent form
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_edit_button_and_edit_mode() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "agent-edit-btn",
            "\"Edit\"",
            "startAgentEdit",
            "editingAgentId",
            "clearAgentEditMode",
            "Edit agent",
            "Save changes",
            // Edit saves in place via PATCH on the editing agent's id
            // (not the create endpoint and not the clone endpoint).
            "/api/projects/${currentProjectId}/agents/${editingAgentId}",
            "jsonOptions(\"PATCH\"",
            // Clone behaviour is preserved.
            "startAgentClone",
            "/clone",
        ],
    );
}

// ---------------------------------------------------------------------------
// 2. app.js: edit pre-fills every editable agent setting from the agent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_edit_prefills_agent_form_fields() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "agent-slug",
            "agent-description",
            "agent-provider",
            "agent-model",
            "agent-variant",
            "agent-system",
            "agent-permission-preset",
            "agent-color",
            "agent-max-concurrent",
            "agent-tags",
            "agent-enabled",
        ],
    );
}

// ---------------------------------------------------------------------------
// 3. index.html: form hooks the edit mode toggles (title / submit / cancel)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_html_edit_form_hooks() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    assert_contains_all(
        &body,
        "GET /",
        &[
            "agent-form-title",
            "agent-form-submit-btn",
            "agent-edit-source",
            "agent-edit-cancel-btn",
            "agent-clone-source",
            "agent-clone-cancel-btn",
            "Cancel edit",
        ],
    );
}

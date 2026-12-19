//! Static-contract tests for the Agents-tab Clone button.
//!
//! Contract (future impl):
//! - Every custom agent rendered in the Agents panel has a "Clone" button
//!   (class `agent-clone-btn`) that prepares a clone: `startAgentClone(agent)`
//!   pre-fills the create-agent form with the source agent's settings
//!   (slug suggested as `<slug>-copy`, description, provider, model,
//!   variant, system, permission preset, color, max_concurrent, tags) so
//!   the user can change e.g. the model before submitting.
//! - While cloning, the form submits to
//!   `POST /api/projects/{id}/agents/{cloningAgentId}/clone` with the
//!   (possibly edited) form values as overrides; a cancel control clears
//!   clone mode back to plain create.
//! - `static/index.html` provides the hooks the JS toggles:
//!   `agent-form-title`, `agent-form-submit-btn`, `agent-clone-source`,
//!   `agent-clone-cancel-btn`.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-agent-clone-ui-{}.sqlite",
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
// Agents are file-defined: no clone button, form, or clone endpoint in UI.
// ---------------------------------------------------------------------------

fn assert_contains_none(body: &str, uri: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|n| body.contains(n))
        .collect();
    assert!(
        present.is_empty(),
        "{uri} must not contain {needles:?}; present: {present:?}"
    );
}

#[tokio::test]
async fn app_js_has_no_clone_button_or_clone_mode() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_none(
        &body,
        "GET /app.js",
        &[
            "agent-clone-btn",
            "startAgentClone",
            "cloningAgentId",
            "/clone",
            "agent-edit-btn",
            "startAgentEdit",
        ],
    );
    assert_contains_all(
        &body,
        "GET /app.js",
        &["agent-file-path", "orphaned", "/agents/sync"],
    );
}

#[tokio::test]
async fn app_js_has_no_agent_edit_form_fields() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_none(
        &body,
        "GET /app.js",
        &[
            "agent-slug",
            "agent-description",
            "agent-variant",
            "agent-system",
            "agent-permission-preset",
            "agent-color",
            "agent-max-concurrent",
            "agent-tags",
            "permission_preset",
        ],
    );
}

#[tokio::test]
async fn index_html_has_no_agent_form() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    assert_contains_none(
        &body,
        "GET /",
        &[
            "agent-form-title",
            "agent-form-submit-btn",
            "agent-clone-source",
            "agent-clone-cancel-btn",
            "create-agent-form",
        ],
    );
    assert_contains_all(&body, "GET /", &["agents-sync-btn", ".opencode/agents"]);
}

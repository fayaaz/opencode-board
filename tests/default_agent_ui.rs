//! RED-phase static-contract tests for the per-project `default_agent` UI.
//!
//! Pins only the frontend contract in the static assets (`/`, `/app.js`),
//! fetched unauthenticated via oneshot (the `tests/landing_ui.rs` /
//! `tests/ui_theme.rs` pattern). No production code is changed by this file;
//! the implementation must make this pass.
//!
//! Ticket (UI part): per-project `default_agent` (`ticket_start.default_agent`,
//! default built-in `build`) editable via Project settings API/UI. The
//! new-card drawer must preselect the project default pinned agent (default
//! `build`) and show it clearly; the built-in build agent must be
//! selectable/visible.
//!
//! Implementer-facing contract pinned here:
//! - `static/index.html` (GET `/`) contains:
//!   - `id="project-ticket-default-agent"` — a select in the Project settings
//!     ticket-start form for choosing the project default agent.
//!   - `id="drawer-pinned-agent-hint"` — a clear hint/description element near
//!     the drawer pinned-agent picker showing the default agent / that new
//!     cards use the project default (default `build`).
//!   - Existing `id="drawer-pinned-agent"` remains (sanity / no regression).
//!   - `id="project-settings-form"` remains (sanity / no regression).
//! - `static/app.js` (GET `/app.js`) contains ALL of:
//!   - `"project-ticket-default-agent"` (settings UI loads/saves the select)
//!   - `"drawer-pinned-agent-hint"` (drawer hint updated/rendered)
//!   - `"default_agent"` (reads/writes `ticket_start.default_agent` via the
//!     settings API)
//!   - `"build (built-in default)"` (the built-in build option label shown in
//!     the pinned-agent/default-agent pickers)
//!   - `"/api/projects/"` and `"/settings"` (the new-card default preselect
//!     path reads the project's settings)
//!   - `"loadNewCardDefaultAgent"` (named helper for this flow: fetches the
//!     project settings and preselects the project default pinned agent in
//!     the new-card drawer, falling back to `"build"`)

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-default-agent-ui-{}.sqlite",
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

/// Collect every needle absent from `body`, prefixed with its URI, into
/// `missing` (so a RED failure lists exactly which substrings are absent
/// today, across both assets at once).
fn collect_missing(body: &str, uri: &str, needles: &[&str], missing: &mut Vec<String>) {
    for needle in needles {
        if !body.contains(needle) {
            missing.push(format!("{uri} missing {needle:?}"));
        }
    }
}

#[tokio::test]
async fn default_agent_ui_contract_present() {
    let app = test_app().await;
    let index_body = get_ok_text(app.clone(), "/").await;
    let app_js_body = get_ok_text(app, "/app.js").await;

    let mut missing: Vec<String> = Vec::new();
    collect_missing(
        &index_body,
        "GET /",
        &[
            r#"id="project-ticket-default-agent""#,
            r#"id="drawer-pinned-agent-hint""#,
            // Sanity / no regression: pre-existing hooks must remain.
            r#"id="drawer-pinned-agent""#,
            r#"id="project-settings-form""#,
        ],
        &mut missing,
    );
    collect_missing(
        &app_js_body,
        "GET /app.js",
        &[
            "project-ticket-default-agent",
            "drawer-pinned-agent-hint",
            "default_agent",
            "build (built-in default)",
            "/api/projects/",
            "/settings",
            "loadNewCardDefaultAgent",
        ],
        &mut missing,
    );

    assert!(
        missing.is_empty(),
        "default-agent UI contract missing {} needle(s):\n  {}\n\
         (GET / is {} chars, GET /app.js is {} chars)",
        missing.len(),
        missing.join("\n  "),
        index_body.chars().count(),
        app_js_body.chars().count()
    );
}

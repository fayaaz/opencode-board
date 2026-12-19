//! RED-phase static-contract tests for landing UI feedback.
//!
//! Pins only the frontend contract in the static assets (`/`, `/app.js`,
//! `/style.css`), fetched unauthenticated via oneshot (the `tests/ui_theme.rs`
//! pattern). No production code is changed by this file; the implementation
//! must make these pass.
//!
//! Bug: clicking Approve starts backend landing (202) but the UI gives no
//! feedback — the drawer closes via a generic handler, the card sits in
//! Review looking unchanged while merge+tests run, and no landing status
//! is shown anywhere in the UI (`landing_status` grep in `static/` = 0).
//!
//! Implementer-facing contract pinned here:
//! - `static/index.html` contains `id="drawer-landing-row"` (drawer landing
//!   status row, hidden by default).
//! - `static/app.js` keeps internal identifiers `"landing_status"` /
//!   `"landing-badge"`, but uses user-facing "merging" wording
//!   (`"Merging in progress"`, `"Merging…"`, `"Merge failed"`, …) and no
//!   longer contains the old `"Landing in progress"` / `"Landing failed"` /
//!   `"Pre-landing hook:"` / `"Post-landing hook:"` strings.
//! - `static/index.html` uses "merging" wording (`"<h3>Merging</h3>"`,
//!   `"Merge strategy"`, `"Block merging (default, safest)"`, …).
//! - `static/style.css` contains `".landing-badge"`.
//! - app.js approve flow: on a 202 landing response the drawer STAYS open
//!   showing landing progress (implementer choice of internal functions;
//!   presence of the strings above is the pin).

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-landing-ui-{}.sqlite",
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

/// Assert `body` contains none of the needles, reporting every stale one
/// (so a RED failure lists exactly which old user-facing strings remain).
fn assert_contains_none(body: &str, uri: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| body.contains(needle))
        .collect();
    assert!(
        present.is_empty(),
        "{uri} should contain none of {needles:?}; still present: {present:?} \
         (body is {} chars)",
        body.chars().count()
    );
}

// ---------------------------------------------------------------------------
// 1. index.html has the drawer landing status row
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_has_landing_row() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    assert_contains_all(&body, "GET /", &[r#"id="drawer-landing-row""#]);
}

// ---------------------------------------------------------------------------
// 2. app.js surfaces merging status / progress / badge with user-facing
//    "merge" wording, while keeping the internal landing identifiers intact.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_landing_feedback() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    // Internal API/CSS identifiers stay compatible (card 74a599f0).
    assert_contains_all(&body, "GET /app.js", &["landing_status", "landing-badge"]);
    // New user-facing terminology.
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "Merging in progress",
            "Merge failed",
            "Merging…",
            "Merge needs your decision",
            "Merged ",
            "Merge needs input",
            "Pre-merge hook:",
            "Post-merge hook:",
            "Post-merge agent:",
            "Merge command:",
            "no confident merge plan",
        ],
    );
    // Old user-facing "Landing" wording is gone. Internal identifiers,
    // function names, comments and `.opencode/landing.md` are intentionally
    // not part of this assertion.
    assert_contains_none(
        &body,
        "GET /app.js",
        &[
            "Landing in progress",
            "Landing failed",
            "Landing needs your decision",
            "Landing needs input",
            "Pre-landing hook:",
            "Post-landing hook:",
        ],
    );
}

// ---------------------------------------------------------------------------
// 2b. index.html uses the new user-facing "merging" terminology in the
//     drawer/status and project settings sections (card 74a599f0).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_html_merging_terminology() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    assert_contains_all(
        &body,
        "GET /",
        &[
            "<h3>Merging</h3>",
            "Merge strategy",
            "Pre-merge command",
            "Post-merge command",
            "Post-merge agent follow-up prompt",
            "Require clean ticket worktree before merging",
            "Send merge failures back to the card agent automatically",
            "Block merging (default, safest)",
        ],
    );
}

// ---------------------------------------------------------------------------
// 3. style.css styles the landing badge
// ---------------------------------------------------------------------------

#[tokio::test]
async fn css_landing_badge() {
    let app = test_app().await;
    let body = get_ok_text(app, "/style.css").await;
    assert_contains_all(&body, "GET /style.css", &[".landing-badge"]);
}

#[tokio::test]
async fn landing_preview_and_followup_settings_are_exposed_in_ui() {
    let app = test_app().await;
    let html = get_ok_text(app.clone(), "/").await;
    assert_contains_all(
        &html,
        "GET /",
        &[
            r#"id="drawer-landing-preview-row""#,
            r#"id="drawer-landing-preview-text""#,
            r#"id="project-landing-post-command""#,
            r#"id="project-landing-test-workdir""#,
            r#"id="project-landing-dirty-policy""#,
            r#"id="project-landing-custom-command""#,
            r#"id="project-landing-pr-command""#,
        ],
    );
    let js = get_ok_text(app.clone(), "/app.js").await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "landing-preview",
            "landingPreviewText",
            "post_landing_command",
            "test_working_directory",
            "dirty_main_policy",
            "custom_command",
            "pr_command",
        ],
    );
    let css = get_ok_text(app, "/style.css").await;
    assert_contains_all(&css, "GET /style.css", &[".drawer-landing-preview"]);
}

// ---------------------------------------------------------------------------
// 4. Project settings UI exposes the post-landing agent follow-up fields
//    (`landing.post_landing_prompt` / `landing.post_landing_session`):
//    the settings form needs controls for both, and app.js must load/save
//    them like the other landing fields.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_landing_agent_settings_are_exposed_in_ui() {
    let app = test_app().await;
    let html = get_ok_text(app.clone(), "/").await;
    assert_contains_all(
        &html,
        "GET /",
        &[
            // Existing project-landing settings form context.
            r#"id="project-landing-post-command""#,
            r#"id="project-landing-pr-command""#,
            // Post-landing agent follow-up controls.
            r#"id="project-landing-post-prompt""#,
            r#"id="project-landing-post-session""#,
        ],
    );
    let js = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &["post_landing_prompt", "post_landing_session"],
    );
}

// ---------------------------------------------------------------------------
// landing.send_to_agent_on_failure UI surfaces (card 45dac2f5)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn landing_send_to_agent_on_failure_settings_are_exposed_in_ui() {
    let app = test_app().await;
    let html = get_ok_text(app.clone(), "/").await;
    assert_contains_all(
        &html,
        "GET /",
        &[
            // Project settings form checkbox (the single home for this setting).
            r#"id="project-landing-send-on-failure""#,
        ],
    );
    // The separate first-approval landing-setup modal is gone: its checkbox
    // must not survive as a duplicate/conflicting control (card 74a599f0).
    assert_contains_none(&html, "GET /", &[r#"id="landing-setup-send-on-failure""#]);
    let js = get_ok_text(app, "/app.js").await;
    assert_contains_all(&js, "GET /app.js", &["send_to_agent_on_failure"]);
}

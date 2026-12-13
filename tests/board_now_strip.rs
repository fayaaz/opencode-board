use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-now-strip-{}.sqlite",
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

fn assert_contains_all(context: &str, body: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{context} should contain all substrings; missing: {missing:?}"
    );
}

#[tokio::test]
async fn index_html_has_now_strip() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/").await;
    assert_eq!(status, StatusCode::OK, "GET / body: {body}");
    assert_contains_all("GET /", &body, &["id=\"board-now-strip\""]);
}

#[tokio::test]
async fn app_js_renders_strip() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js body: {body}");
    assert_contains_all(
        "GET /app.js",
        &body,
        &[
            "renderBoardNowStrip",
            "board-now-strip",
            "now-chip",
            "In Progress",
            "Review",
            "Ready",
        ],
    );
}

#[tokio::test]
async fn app_js_chip_shows_agent_and_model() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js body: {body}");
    // "starting" is the pending-acceptance label for Ready cards with session_id.
    assert_contains_all(
        "GET /app.js",
        &body,
        &["agent_slug", "agent_model_id", "starting"],
    );
}

#[tokio::test]
async fn app_js_chip_clickable() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js body: {body}");
    // The chip carries the card id (data-card-id) for the click/openDrawer handler.
    assert_contains_all("GET /app.js", &body, &["now-chip", "data-card-id"]);
}

#[tokio::test]
async fn css_strip_styles() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/style.css").await;
    assert_eq!(status, StatusCode::OK, "GET /style.css body: {body}");
    // Spec to implementer: container carries BOTH id and class; this asserts the id selector.
    assert_contains_all(
        "GET /style.css",
        &body,
        &[".now-chip", "#board-now-strip"],
    );
}

#[tokio::test]
async fn strip_uses_board_data() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js body: {body}");
    // Definition plus a call site in board loading code => at least two occurrences.
    let count = body.matches("renderBoardNowStrip(").count();
    assert!(
        count >= 2,
        "GET /app.js should contain \"renderBoardNowStrip(\" at least twice \
         (definition + call site, e.g. renderBoardNowStrip(board...)); found {count} occurrence(s)"
    );
}

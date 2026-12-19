use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path =
        std::env::temp_dir().join(format!("opencode-board-static-{}.sqlite", Uuid::new_v4()));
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

fn content_type(headers: &HeaderMap) -> String {
    headers
        .get("content-type")
        .map(|value| value.to_str().unwrap_or_default().to_owned())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

#[tokio::test]
async fn root_serves_html_app_shell() {
    let app = test_app().await;
    let (status, headers, body) = get_text(app, "/").await;
    assert_eq!(status, StatusCode::OK, "GET / body: {body}");
    assert!(
        content_type(&headers).contains("text/html"),
        "GET / content-type should contain text/html, got: {}",
        content_type(&headers)
    );
    assert!(
        body.contains("id=\"app\""),
        "GET / should contain id=\"app\""
    );
    assert!(
        body.contains("id=\"auth-view\""),
        "GET / should contain id=\"auth-view\" login/bootstrap container"
    );
    assert!(
        body.contains("/app.js") && body.contains("src="),
        "GET / should reference /app.js via src="
    );
    assert!(
        body.contains("/style.css") && body.contains("href="),
        "GET / should reference /style.css via href="
    );
}

#[tokio::test]
async fn app_js_served_as_javascript_with_expected_content() {
    let app = test_app().await;
    let (status, headers, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js body: {body}");
    assert!(
        content_type(&headers).contains("javascript"),
        "GET /app.js content-type should contain javascript, got: {}",
        content_type(&headers)
    );
    assert!(
        body.chars().count() > 2000,
        "GET /app.js body should be > 2000 chars, got {} chars",
        body.chars().count()
    );
    assert!(body.contains("fetch("), "app.js should contain fetch(");
    assert!(
        body.contains("/api/projects"),
        "app.js should contain /api/projects"
    );
    assert!(
        body.contains("/api/coordinator/tick"),
        "app.js should contain /api/coordinator/tick"
    );
}

#[tokio::test]
async fn style_css_served_as_text_css() {
    let app = test_app().await;
    let (status, headers, body) = get_text(app, "/style.css").await;
    assert_eq!(status, StatusCode::OK, "GET /style.css body: {body}");
    assert!(
        content_type(&headers).contains("text/css"),
        "GET /style.css content-type should contain text/css, got: {}",
        content_type(&headers)
    );
    assert!(
        body.chars().count() > 500,
        "GET /style.css body should be > 500 chars, got {} chars",
        body.chars().count()
    );
}

#[tokio::test]
async fn unknown_route_returns_404_without_spa_fallback() {
    let app = test_app().await;
    let (status, _headers, _body) = get_text(app, "/definitely-not-a-route").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn app_js_accessible_without_auth_cookie() {
    // get_text sends no Cookie header at all.
    let app = test_app().await;
    let (status, headers, body) = get_text(app, "/app.js").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js without auth cookie should be 200, body: {body}"
    );
    assert!(
        content_type(&headers).contains("javascript"),
        "GET /app.js content-type should contain javascript, got: {}",
        content_type(&headers)
    );
    assert!(body.contains("fetch("), "app.js should contain fetch(");
}

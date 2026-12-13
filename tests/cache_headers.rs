use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-cache-headers-{}.sqlite",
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

fn cache_control(headers: &HeaderMap) -> String {
    headers
        .get("cache-control")
        .map(|value| value.to_str().unwrap_or_default().to_owned())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn assert_no_cache(uri: &str, headers: &HeaderMap) {
    assert!(
        headers.contains_key("cache-control"),
        "GET {uri} should have a Cache-Control header, got headers: {headers:?}"
    );
    assert!(
        cache_control(headers).contains("no-cache"),
        "GET {uri} Cache-Control should contain \"no-cache\", got: {}",
        cache_control(headers)
    );
}

#[tokio::test]
async fn root_no_cache() {
    let app = test_app().await;
    let (status, headers, body) = get_text(app, "/").await;
    assert_eq!(status, StatusCode::OK, "GET / body: {body}");
    assert_no_cache("/", &headers);
}

#[tokio::test]
async fn app_js_no_cache() {
    let app = test_app().await;
    let (status, headers, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js body: {body}");
    assert_no_cache("/app.js", &headers);
}

#[tokio::test]
async fn style_css_no_cache() {
    let app = test_app().await;
    let (status, headers, body) = get_text(app, "/style.css").await;
    assert_eq!(status, StatusCode::OK, "GET /style.css body: {body}");
    assert_no_cache("/style.css", &headers);
}

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-foundation-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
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
    (status, headers, bytes)
}

async fn get_json(app: Router, uri: &str) -> (StatusCode, HeaderMap, Value) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        panic!(
            "response for {uri} should be JSON, got: {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, headers, value)
}

#[tokio::test]
async fn healthz_returns_ok() {
    let app = test_app().await;
    let (status, _headers, body) = get_json(app, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn setup_status_needs_setup_before_any_user() {
    let app = test_app().await;
    let (status, _headers, body) = get_json(app, "/api/auth/setup-status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["needs_setup"], true);
}

#[tokio::test]
async fn unauthenticated_projects_returns_401() {
    let app = test_app().await;
    let request = Request::builder()
        .method("GET")
        .uri("/api/projects")
        .body(Body::empty())
        .expect("request should build");
    let (status, _headers, _bytes) = send(app, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_route_returns_404() {
    let app = test_app().await;
    let request = Request::builder()
        .method("GET")
        .uri("/definitely-not-a-route")
        .body(Body::empty())
        .expect("request should build");
    let (status, _headers, _bytes) = send(app, request).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

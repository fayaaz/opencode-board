use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!("opencode-board-auth-{}.sqlite", Uuid::new_v4()));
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

fn set_cookie(headers: &HeaderMap) -> String {
    headers
        .get(header::SET_COOKIE)
        .expect("response should have a Set-Cookie header")
        .to_str()
        .expect("Set-Cookie should be valid UTF-8")
        .to_owned()
}

/// Extract the bare `session=...` pair suitable for a `Cookie` request header.
fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = set_cookie(headers);
    raw.split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .expect("Set-Cookie should contain a session= cookie")
        .to_owned()
}

async fn post_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let request = builder
        .body(Body::from(
            serde_json::to_string(payload).expect("payload should serialize"),
        ))
        .expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn get(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let request = builder.body(Body::empty()).expect("request should build");
    send(app, request).await
}

async fn bootstrap(app: Router) -> (StatusCode, HeaderMap, Value) {
    post_json(
        app,
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await
}

#[tokio::test]
async fn setup_status_true_before_and_false_after_bootstrap() {
    let app = test_app().await;

    let (status, _h, body) = get(app.clone(), "/api/auth/setup-status", None).await;
    assert_eq!(status, StatusCode::OK);
    let before: Value = serde_json::from_slice(&body).expect("setup-status should be JSON");
    assert_eq!(before["needs_setup"], true);

    let (status, _h, _body) = bootstrap(app.clone()).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _h, body) = get(app, "/api/auth/setup-status", None).await;
    assert_eq!(status, StatusCode::OK);
    let after: Value = serde_json::from_slice(&body).expect("setup-status should be JSON");
    assert_eq!(after["needs_setup"], false);
}

#[tokio::test]
async fn bootstrap_creates_admin_and_sets_cookie() {
    let app = test_app().await;
    let (status, headers, body) = bootstrap(app).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(
        body["id"].is_string() && !body["id"].as_str().unwrap().is_empty(),
        "bootstrap response should have a non-empty id, got: {body}"
    );
    assert_eq!(body["email"], EMAIL);
    assert_eq!(body["name"], NAME);
    assert_eq!(body["is_admin"], true);

    let cookie = set_cookie(&headers);
    assert!(
        cookie.contains("session="),
        "Set-Cookie should contain session=, got: {cookie}"
    );
    assert!(
        cookie.contains("HttpOnly"),
        "Set-Cookie should contain HttpOnly, got: {cookie}"
    );
}

#[tokio::test]
async fn second_bootstrap_returns_409() {
    let app = test_app().await;
    let (status, _h, _b) = bootstrap(app.clone()).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _h, _b) = bootstrap(app).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn bootstrap_short_password_returns_400() {
    let app = test_app().await;
    let (status, _h, _b) = post_json(
        app,
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": "short" }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn login_correct_credentials_returns_200_and_cookie() {
    let app = test_app().await;
    let (status, _h, _b) = bootstrap(app.clone()).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, headers, _b) = post_json(
        app,
        "/api/auth/login",
        &json!({ "email": EMAIL, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cookie = set_cookie(&headers);
    assert!(
        cookie.contains("session="),
        "login Set-Cookie should contain session=, got: {cookie}"
    );
    assert!(
        cookie.contains("HttpOnly"),
        "login Set-Cookie should contain HttpOnly, got: {cookie}"
    );
}

#[tokio::test]
async fn login_wrong_password_returns_401() {
    let app = test_app().await;
    let (status, _h, _b) = bootstrap(app.clone()).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _h, _b) = post_json(
        app,
        "/api/auth/login",
        &json!({ "email": EMAIL, "password": "wrong-password" }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_unknown_email_returns_401() {
    let app = test_app().await;
    let (status, _h, _b) = bootstrap(app.clone()).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _h, _b) = post_json(
        app,
        "/api/auth/login",
        &json!({ "email": "nobody@example.com", "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn me_with_cookie_returns_200() {
    let app = test_app().await;
    let (status, headers, _b) = bootstrap(app.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    let cookie = session_cookie_pair(&headers);

    let (status, _h, bytes) = get(app, "/api/auth/me", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        body.contains(EMAIL),
        "/me response should contain the user email, got: {body}"
    );
}

#[tokio::test]
async fn me_without_cookie_returns_401() {
    let app = test_app().await;
    let (status, _h, _b) = bootstrap(app.clone()).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _h, _bytes) = get(app, "/api/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn logout_then_me_with_same_cookie_returns_401() {
    let app = test_app().await;
    let (status, headers, _b) = bootstrap(app.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    let cookie = session_cookie_pair(&headers);

    let builder = Request::builder()
        .method("POST")
        .uri("/api/auth/logout")
        .header(header::COOKIE, &cookie);
    let request = builder.body(Body::empty()).expect("request should build");
    let (status, _h, _bytes) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _h, _bytes) = get(app, "/api/auth/me", Some(&cookie)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

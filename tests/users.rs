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

const USER_EMAIL: &str = "user@example.com";
const USER_NAME: &str = "Regular User";
const USER_PASSWORD: &str = "user-password-123";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!("opencode-board-users-{}.sqlite", Uuid::new_v4()));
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

/// Extract the bare `session=...` pair suitable for a `Cookie` request header.
fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("response should have a Set-Cookie header")
        .to_str()
        .expect("Set-Cookie should be valid UTF-8");
    raw.split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .expect("Set-Cookie should contain a session= cookie")
        .to_owned()
}

async fn request_json(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<&Value>,
) -> (StatusCode, HeaderMap, Value, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match payload {
        Some(payload) => {
            Body::from(serde_json::to_string(payload).expect("payload should serialize"))
        }
        None => Body::empty(),
    };
    let request = builder.body(body).expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value, bytes)
}

async fn post_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    let (status, headers, value, _bytes) =
        request_json(app, "POST", uri, cookie, Some(payload)).await;
    (status, headers, value)
}

async fn get_raw(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value, Vec<u8>) {
    request_json(app, "GET", uri, cookie, None).await
}

/// Bootstraps the admin and returns `(admin_cookie, admin_body)`.
async fn bootstrap_admin(app: Router) -> (String, Value) {
    let (status, headers, body) = post_json(
        app,
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "bootstrap should succeed, got body: {body}"
    );
    (session_cookie_pair(&headers), body)
}

async fn create_user_ok(
    app: Router,
    cookie: &str,
    email: &str,
    name: &str,
    password: &str,
) -> Value {
    let (status, _h, body) = post_json(
        app,
        "/api/users",
        &json!({ "email": email, "name": name, "password": password }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create user should succeed, got body: {body}"
    );
    body
}

async fn login_ok(app: Router, email: &str, password: &str) -> (String, Value) {
    let (status, headers, body) = post_json(
        app,
        "/api/auth/login",
        &json!({ "email": email, "password": password }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "login should succeed, got body: {body}"
    );
    (session_cookie_pair(&headers), body)
}

#[tokio::test]
async fn admin_create_user_returns_201_and_new_user_can_login_and_me() {
    let app = test_app().await;
    let (admin_cookie, _admin) = bootstrap_admin(app.clone()).await;

    let (status, _h, body) = post_json(
        app.clone(),
        "/api/users",
        &json!({ "email": USER_EMAIL, "name": USER_NAME, "password": USER_PASSWORD }),
        Some(&admin_cookie),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert!(
        body["id"].is_string() && !body["id"].as_str().unwrap().is_empty(),
        "created user should have a non-empty string id, got: {body}"
    );
    assert_eq!(body["email"], USER_EMAIL);
    assert_eq!(body["name"], USER_NAME);
    assert_eq!(body["is_admin"], false);
    assert!(
        body.get("password").is_none(),
        "created user must not expose password, got: {body}"
    );
    assert!(
        body.get("password_hash").is_none(),
        "created user must not expose password_hash, got: {body}"
    );
    let created_id = body["id"].clone();

    let (user_cookie, login_body) = login_ok(app.clone(), USER_EMAIL, USER_PASSWORD).await;
    assert_eq!(login_body["id"], created_id);
    assert_eq!(login_body["email"], USER_EMAIL);
    assert_eq!(login_body["is_admin"], false);

    let (status, _h, me, _bytes) = get_raw(app, "/api/auth/me", Some(&user_cookie)).await;
    assert_eq!(status, StatusCode::OK, "body: {me}");
    assert_eq!(me["id"], created_id);
    assert_eq!(me["email"], USER_EMAIL);
    assert_eq!(me["name"], USER_NAME);
    assert_eq!(me["is_admin"], false);
}

#[tokio::test]
async fn non_admin_create_user_returns_403() {
    let app = test_app().await;
    let (admin_cookie, _admin) = bootstrap_admin(app.clone()).await;
    let _created = create_user_ok(
        app.clone(),
        &admin_cookie,
        USER_EMAIL,
        USER_NAME,
        USER_PASSWORD,
    )
    .await;
    let (user_cookie, _login) = login_ok(app.clone(), USER_EMAIL, USER_PASSWORD).await;

    let (status, _h, _body) = post_json(
        app,
        "/api/users",
        &json!({
            "email": "second@example.com",
            "name": "Second User",
            "password": "second-password-123",
        }),
        Some(&user_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unauthenticated_create_user_returns_401() {
    let app = test_app().await;
    let (_admin_cookie, _admin) = bootstrap_admin(app.clone()).await;

    let (status, _h, _body) = post_json(
        app,
        "/api/users",
        &json!({ "email": USER_EMAIL, "name": USER_NAME, "password": USER_PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn create_user_duplicate_email_returns_409() {
    let app = test_app().await;
    let (admin_cookie, _admin) = bootstrap_admin(app.clone()).await;
    let _created = create_user_ok(
        app.clone(),
        &admin_cookie,
        USER_EMAIL,
        USER_NAME,
        USER_PASSWORD,
    )
    .await;

    let (status, _h, _body) = post_json(
        app,
        "/api/users",
        &json!({
            "email": USER_EMAIL,
            "name": "Duplicate User",
            "password": "duplicate-password-123",
        }),
        Some(&admin_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn create_user_short_password_returns_400() {
    let app = test_app().await;
    let (admin_cookie, _admin) = bootstrap_admin(app.clone()).await;

    let (status, _h, _body) = post_json(
        app,
        "/api/users",
        &json!({ "email": USER_EMAIL, "name": USER_NAME, "password": "short" }),
        Some(&admin_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn list_users_as_admin_includes_admin_and_created_user_without_password_fields() {
    let app = test_app().await;
    let (admin_cookie, admin) = bootstrap_admin(app.clone()).await;
    let created = create_user_ok(
        app.clone(),
        &admin_cookie,
        USER_EMAIL,
        USER_NAME,
        USER_PASSWORD,
    )
    .await;

    let (status, _h, body, bytes) = get_raw(app, "/api/users", Some(&admin_cookie)).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    let users = body
        .as_array()
        .expect("GET /api/users should return an array");

    let admin_entry = users
        .iter()
        .find(|user| user["email"] == EMAIL)
        .unwrap_or_else(|| panic!("user list should include the bootstrap admin, got: {body}"));
    assert_eq!(admin_entry["id"], admin["id"]);
    assert_eq!(admin_entry["is_admin"], true);

    let created_entry = users
        .iter()
        .find(|user| user["email"] == USER_EMAIL)
        .unwrap_or_else(|| panic!("user list should include the created user, got: {body}"));
    assert_eq!(created_entry["id"], created["id"]);
    assert_eq!(created_entry["name"], USER_NAME);
    assert_eq!(created_entry["is_admin"], false);

    for user in users {
        assert!(
            user.get("password").is_none(),
            "user list must never expose password, got: {user}"
        );
        assert!(
            user.get("password_hash").is_none(),
            "user list must never expose password_hash, got: {user}"
        );
    }

    let raw = String::from_utf8_lossy(&bytes);
    assert!(
        !raw.contains("password_hash"),
        "user list JSON must not contain password_hash, got: {raw}"
    );
    assert!(
        !raw.contains(USER_PASSWORD) && !raw.contains(PASSWORD),
        "user list JSON must not contain any password value, got: {raw}"
    );
}

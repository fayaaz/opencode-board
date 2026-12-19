use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!("opencode-board-board-{}.sqlite", Uuid::new_v4()));
    format!("sqlite://{}?mode=rwc", path.display())
}

/// A fresh, real directory used as the parent for test project directories.
fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("opencode-board-board-root-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

/// A real subdirectory under `root`.
fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
}

/// A real directory outside the temp parent used by `setup`.
fn outside_dir() -> PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("opencode-board-board-outside-{}", Uuid::new_v4()))
        .join("elsewhere");
    std::fs::create_dir_all(&dir).expect("outside dir should be creatable");
    std::fs::canonicalize(&dir).expect("outside dir should canonicalize")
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
) -> (StatusCode, HeaderMap, Value) {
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
    (status, headers, value)
}

async fn post_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "POST", uri, cookie, Some(payload)).await
}

async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None).await
}

async fn patch_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PATCH", uri, cookie, Some(payload)).await
}

async fn delete_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "DELETE", uri, cookie, None).await
}

/// Builds an app with a fresh temp parent dir, bootstraps the admin, and
/// returns `(app, admin_cookie, temp_parent)`.
async fn setup() -> (Router, String, PathBuf) {
    let root = temp_project_root();
    let config = Config::for_test(&temp_database_url());
    let app = build_app(config).await.expect("build_app should succeed");

    let (status, headers, _body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap should succeed");
    let cookie = session_cookie_pair(&headers);
    (app, cookie, root)
}

async fn create_project_ok(app: Router, cookie: &str, name: &str, directory: &Path) -> Value {
    let (status, _h, body) = post_json(
        app,
        "/api/projects",
        &json!({ "name": name, "directory": directory.display().to_string() }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got body: {body}"
    );
    body
}

async fn get_board_ok(app: Router, cookie: &str, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/board"),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get board should succeed, got body: {body}"
    );
    body
}

fn lists(board: &Value) -> &Vec<Value> {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
}

fn list_by_kind<'a>(board: &'a Value, kind: &str) -> &'a Value {
    lists(board)
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))
}

fn list_by_name<'a>(board: &'a Value, name: &str) -> &'a Value {
    lists(board)
        .iter()
        .find(|list| list["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("board should have a {name} list, got: {board}"))
}

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    list_by_kind(board, kind)["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{kind} list should have a string id, got: {board}"))
        .to_owned()
}

/// Card ids in a list, tolerating full card objects or bare id strings.
fn card_ids(list: &Value) -> Vec<String> {
    list["cards"]
        .as_array()
        .expect("list.cards should be an array")
        .iter()
        .map(|card| {
            card.as_str()
                .map(str::to_owned)
                .or_else(|| card["id"].as_str().map(str::to_owned))
                .unwrap_or_else(|| panic!("board card should have an id, got: {card}"))
        })
        .collect()
}

async fn create_card_ok(
    app: Router,
    cookie: &str,
    project_id: &str,
    title: &str,
    list_id: Option<&str>,
) -> Value {
    let mut payload = json!({ "project_id": project_id, "title": title });
    if let Some(list_id) = list_id {
        payload["list_id"] = json!(list_id);
    }
    let (status, _h, body) = post_json(app, "/api/cards", &payload, Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got body: {body}"
    );
    body
}

#[tokio::test]
async fn create_project_returns_201_with_id_name_directory() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");

    let (status, _h, body) = post_json(
        app,
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert!(
        body["id"].is_string() && !body["id"].as_str().unwrap().is_empty(),
        "created project should have a non-empty string id, got: {body}"
    );
    assert_eq!(body["name"], "Alpha");
    assert_eq!(body["directory"], dir.display().to_string());
}

#[tokio::test]
async fn create_project_duplicate_directory_returns_409() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let _created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;

    let (status, _h, _body) = post_json(
        app,
        "/api/projects",
        &json!({ "name": "Alpha Again", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn create_project_anywhere_on_host_succeeds() {
    let (app, cookie, _root) = setup().await;
    let dir = outside_dir();

    let (status, _h, body) = post_json(
        app,
        "/api/projects",
        &json!({ "name": "Outside", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "creating a project anywhere on the host should succeed, got body: {body}"
    );
    assert_eq!(
        body["directory"],
        dir.display().to_string(),
        "created project should keep the normalized host directory, got: {body}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn create_project_accepts_symlink_lexically_and_rejects_relative_directory() {
    let (app, cookie, root) = setup().await;

    // `<root>/linked` is a symlink to a directory elsewhere. Local mode must
    // normalize the lexical path only, not resolve the symlink.
    let outside = outside_dir();
    let linked = root.join("linked");
    std::os::unix::fs::symlink(&outside, &linked).expect("symlink should be creatable");

    let (status, _h, body) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Linked", "directory": linked.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "symlink path should be accepted lexically, got body: {body}"
    );
    assert_eq!(
        body["directory"],
        linked.display().to_string(),
        "created project directory must be the lexical path {:?}, not the symlink target {:?}, got: {body}",
        linked.display().to_string(),
        outside.display().to_string()
    );

    let (status, _h, body) = post_json(
        app,
        "/api/projects",
        &json!({ "name": "Relative", "directory": "relative/path" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "relative directory should be rejected, got body: {body}"
    );
    assert!(
        body.to_string().to_lowercase().contains("absolute"),
        "relative-directory error should mention that an absolute path is required, got: {body}"
    );
}

#[tokio::test]
async fn create_project_empty_name_returns_400() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");

    let (status, _h, _body) = post_json(
        app,
        "/api/projects",
        &json!({ "name": "", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn create_project_unauthenticated_returns_401() {
    let (app, _cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");

    let (status, _h, _body) = post_json(
        app,
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn list_projects_contains_created_project() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;

    let (status, _h, body) = get_json(app, "/api/projects", Some(&cookie)).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    let projects = body
        .as_array()
        .expect("GET /api/projects should return an array");
    let found = projects
        .iter()
        .find(|project| project["id"] == created["id"])
        .unwrap_or_else(|| panic!("project list should contain the created project, got: {body}"));
    assert_eq!(found["name"], "Alpha");
    assert_eq!(found["directory"], dir.display().to_string());
}

#[tokio::test]
async fn board_returns_six_seeded_lists_in_order_with_empty_cards() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();

    let (status, _h, board) = get_json(
        app,
        &format!("/api/projects/{project_id}/board"),
        Some(&cookie),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {board}");
    assert_eq!(board["project"]["id"], project_id);
    assert_eq!(board["project"]["name"], "Alpha");
    assert_eq!(board["project"]["directory"], dir.display().to_string());

    let board_lists = lists(&board);
    assert_eq!(
        board_lists.len(),
        6,
        "board should have exactly 6 lists, got: {board}"
    );

    let kinds: Vec<String> = board_lists
        .iter()
        .map(|list| {
            list["kind"]
                .as_str()
                .expect("list kind should be a string")
                .to_owned()
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            "backlog".to_string(),
            "ready".to_string(),
            "in_progress".to_string(),
            "review".to_string(),
            "done".to_string(),
            "blocked".to_string(),
        ]
    );

    let names: Vec<String> = board_lists
        .iter()
        .map(|list| {
            list["name"]
                .as_str()
                .expect("list name should be a string")
                .to_owned()
        })
        .collect();
    assert_eq!(
        names,
        vec![
            "Backlog".to_string(),
            "Ready".to_string(),
            "In Progress".to_string(),
            "Review".to_string(),
            "Done".to_string(),
            "Blocked".to_string(),
        ]
    );

    for list in board_lists {
        assert!(
            list["id"].is_string() && !list["id"].as_str().unwrap().is_empty(),
            "each list should have a non-empty string id, got: {list}"
        );
        assert_eq!(
            list["cards"],
            json!([]),
            "each seeded list should start empty, got: {list}"
        );
    }
}

#[tokio::test]
async fn board_unknown_project_returns_404() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let _created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let unknown_id = Uuid::new_v4().to_string();

    let (status, _h, _body) = get_json(
        app,
        &format!("/api/projects/{unknown_id}/board"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn create_card_defaults_to_backlog_with_expected_fields() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let board = get_board_ok(app.clone(), &cookie, &project_id).await;
    let backlog_id = list_id_by_kind(&board, "backlog");

    let (status, _h, card) = post_json(
        app,
        "/api/cards",
        &json!({ "project_id": project_id, "title": "First card" }),
        Some(&cookie),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "body: {card}");
    assert!(
        card["id"].is_string() && !card["id"].as_str().unwrap().is_empty(),
        "card should have a non-empty string id, got: {card}"
    );
    assert_eq!(card["project_id"], project_id);
    assert_eq!(
        card["list_id"], backlog_id,
        "card should default to the backlog list"
    );
    assert_eq!(card["title"], "First card");
    assert_eq!(card["description"], "");
    assert_eq!(card["priority"], "medium");
    assert_eq!(card["labels"], json!([]));
    assert!(
        card["position"].is_number(),
        "position should be a number, got: {card}"
    );
    assert!(
        card["session_id"].is_null(),
        "session_id should be null, got: {card}"
    );
    assert!(
        card["agent_id"].is_null(),
        "agent_id should be null, got: {card}"
    );
    assert_eq!(card["attempts"], json!(0));
    assert!(
        card["last_error"].is_null(),
        "last_error should be null, got: {card}"
    );
}

#[tokio::test]
async fn create_card_explicit_list_id_respected() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let board = get_board_ok(app.clone(), &cookie, &project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");

    let (status, _h, card) = post_json(
        app,
        "/api/cards",
        &json!({ "project_id": project_id, "title": "Ready card", "list_id": ready_id }),
        Some(&cookie),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "body: {card}");
    assert_eq!(card["list_id"], ready_id);
    assert_eq!(card["title"], "Ready card");
}

#[tokio::test]
async fn create_card_empty_title_returns_400() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();

    let (status, _h, _body) = post_json(
        app,
        "/api/cards",
        &json!({ "project_id": project_id, "title": "" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn create_card_unknown_project_returns_404() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let _created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let unknown_project_id = Uuid::new_v4().to_string();

    let (status, _h, _body) = post_json(
        app,
        "/api/cards",
        &json!({ "project_id": unknown_project_id, "title": "Orphan card" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn create_card_unknown_list_returns_400() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let unknown_list_id = Uuid::new_v4().to_string();

    let (status, _h, _body) = post_json(
        app,
        "/api/cards",
        &json!({ "project_id": project_id, "title": "Card", "list_id": unknown_list_id }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn get_card_by_id_returns_200() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let card = create_card_ok(app.clone(), &cookie, &project_id, "Fetch me", None).await;
    let card_id = card["id"].as_str().expect("card id").to_owned();

    let (status, _h, body) = get_json(app, &format!("/api/cards/{card_id}"), Some(&cookie)).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["id"], card_id);
    assert_eq!(body["project_id"], project_id);
    assert_eq!(body["list_id"], card["list_id"]);
    assert_eq!(body["title"], "Fetch me");
}

#[tokio::test]
async fn get_card_unknown_returns_404() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let _card = create_card_ok(app.clone(), &cookie, &project_id, "Existing card", None).await;
    let unknown_id = Uuid::new_v4().to_string();

    let (status, _h, _body) =
        get_json(app, &format!("/api/cards/{unknown_id}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn patch_card_updates_title_description_priority_labels() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let card = create_card_ok(app.clone(), &cookie, &project_id, "Original", None).await;
    let card_id = card["id"].as_str().expect("card id").to_owned();

    let (status, _h, body) = patch_json(
        app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({
            "title": "Updated title",
            "description": "Some details",
            "priority": "high",
            "labels": ["bug", "ui"],
        }),
        Some(&cookie),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["id"], card_id);
    assert_eq!(body["title"], "Updated title");
    assert_eq!(body["description"], "Some details");
    assert_eq!(body["priority"], "high");
    assert_eq!(body["labels"], json!(["bug", "ui"]));

    let (status, _h, fetched) =
        get_json(app, &format!("/api/cards/{card_id}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "body: {fetched}");
    assert_eq!(fetched["title"], "Updated title");
    assert_eq!(fetched["description"], "Some details");
    assert_eq!(fetched["priority"], "high");
    assert_eq!(fetched["labels"], json!(["bug", "ui"]));
}

#[tokio::test]
async fn patch_card_moves_to_ready_list() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let board = get_board_ok(app.clone(), &cookie, &project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");

    let card = create_card_ok(app.clone(), &cookie, &project_id, "Move me", None).await;
    let card_id = card["id"].as_str().expect("card id").to_owned();
    assert_ne!(card["list_id"], ready_id, "card should not start in Ready");

    let (status, _h, body) = patch_json(
        app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": ready_id }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["list_id"], ready_id);

    let (status, _h, fetched) =
        get_json(app, &format!("/api/cards/{card_id}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "body: {fetched}");
    assert_eq!(fetched["list_id"], ready_id);
}

#[tokio::test]
async fn patch_card_to_other_projects_list_returns_400() {
    let (app, cookie, root) = setup().await;
    let dir_a = project_dir(&root, "alpha");
    let dir_b = project_dir(&root, "beta");
    let project_a = create_project_ok(app.clone(), &cookie, "Alpha", &dir_a).await;
    let project_b = create_project_ok(app.clone(), &cookie, "Beta", &dir_b).await;
    let project_a_id = project_a["id"].as_str().expect("project a id").to_owned();
    let project_b_id = project_b["id"].as_str().expect("project b id").to_owned();

    let board_b = get_board_ok(app.clone(), &cookie, &project_b_id).await;
    let foreign_list_id = list_id_by_kind(&board_b, "backlog");

    let card = create_card_ok(app.clone(), &cookie, &project_a_id, "Mine", None).await;
    let card_id = card["id"].as_str().expect("card id").to_owned();
    let original_list_id = card["list_id"].clone();

    let (status, _h, _body) = patch_json(
        app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": foreign_list_id }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _h, fetched) =
        get_json(app, &format!("/api/cards/{card_id}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "body: {fetched}");
    assert_eq!(
        fetched["list_id"], original_list_id,
        "rejected move should not change the card"
    );
}

#[tokio::test]
async fn patch_card_position_updates_position() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let card = create_card_ok(app.clone(), &cookie, &project_id, "Reposition me", None).await;
    let card_id = card["id"].as_str().expect("card id").to_owned();

    let (status, _h, body) = patch_json(
        app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "position": 1.5 }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["position"], json!(1.5));

    let (status, _h, fetched) =
        get_json(app, &format!("/api/cards/{card_id}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "body: {fetched}");
    assert_eq!(fetched["position"], json!(1.5));
}

#[tokio::test]
async fn patch_card_unknown_returns_404() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let _card = create_card_ok(app.clone(), &cookie, &project_id, "Existing card", None).await;
    let unknown_id = Uuid::new_v4().to_string();

    let (status, _h, _body) = patch_json(
        app,
        &format!("/api/cards/{unknown_id}"),
        &json!({ "title": "Nope" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_card_returns_ok_then_get_404_and_second_delete_404() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let card = create_card_ok(app.clone(), &cookie, &project_id, "Delete me", None).await;
    let card_id = card["id"].as_str().expect("card id").to_owned();

    let (status, _h, body) =
        delete_json(app.clone(), &format!("/api/cards/{card_id}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body, json!({ "status": "ok" }));

    let (status, _h, _body) =
        get_json(app.clone(), &format!("/api/cards/{card_id}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _h, _body) =
        delete_json(app, &format!("/api/cards/{card_id}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn board_reflects_created_and_moved_cards() {
    let (app, cookie, root) = setup().await;
    let dir = project_dir(&root, "alpha");
    let created = create_project_ok(app.clone(), &cookie, "Alpha", &dir).await;
    let project_id = created["id"].as_str().expect("project id").to_owned();
    let board = get_board_ok(app.clone(), &cookie, &project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");

    let staying = create_card_ok(app.clone(), &cookie, &project_id, "Stays in backlog", None).await;
    let moving = create_card_ok(app.clone(), &cookie, &project_id, "Moves to ready", None).await;
    let staying_id = staying["id"].as_str().expect("staying card id").to_owned();
    let moving_id = moving["id"].as_str().expect("moving card id").to_owned();

    let (status, _h, _body) = patch_json(
        app.clone(),
        &format!("/api/cards/{moving_id}"),
        &json!({ "list_id": ready_id }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let board = get_board_ok(app.clone(), &cookie, &project_id).await;
    let backlog_ids = card_ids(list_by_name(&board, "Backlog"));
    let ready_ids = card_ids(list_by_name(&board, "Ready"));

    assert!(
        backlog_ids.contains(&staying_id),
        "Backlog should contain the unmoved card {staying_id}, got: {backlog_ids:?}"
    );
    assert!(
        !backlog_ids.contains(&moving_id),
        "Backlog should not contain the moved card {moving_id}, got: {backlog_ids:?}"
    );
    assert!(
        ready_ids.contains(&moving_id),
        "Ready should contain the moved card {moving_id}, got: {ready_ids:?}"
    );
    assert!(
        !ready_ids.contains(&staying_id),
        "Ready should not contain the unmoved card {staying_id}, got: {ready_ids:?}"
    );
}

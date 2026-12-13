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
    let path = std::env::temp_dir().join(format!(
        "opencode-board-agents-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-agents-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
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
    (status, headers, bytes)
}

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
        Some(payload) => Body::from(
            serde_json::to_string(payload).expect("payload should serialize"),
        ),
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

async fn get_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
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

/// Bootstrap admin + create one project under the temp root.
/// Returns `(app, cookie, project_root, project_dir, project_id)`.
async fn setup() -> (Router, String, PathBuf, PathBuf, String) {
    let root = temp_project_root();
    let mut config = Config::for_test(&temp_database_url());
    config.project_roots = vec![root.clone()];
    let app = build_app(config).await.expect("build_app should succeed");

    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap should succeed, got: {body}");
    let cookie = session_cookie_pair(&headers);

    let dir = project_dir(&root, "alpha");
    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create project should succeed, got: {project}");
    let project_id = project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned();

    (app, cookie, root, dir, project_id)
}

fn fast_coder_payload() -> Value {
    json!({
        "slug": "fast-coder",
        "description": "Fast coder",
        "provider_id": "opencode-go",
        "model_id": "deepseek-v4.1-flash",
        "variant": "high",
        "system": "Ship fast, run tests.",
        "permission_preset": "edit",
        "tags": ["rust"],
        "max_concurrent": 2,
        "color": "#ff0000"
    })
}

async fn create_agent_ok(app: Router, cookie: &str, project_id: &str, payload: &Value) -> Value {
    let (status, _h, body) = post_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        payload,
        Some(cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create agent should succeed, got: {body}");
    body
}

async fn create_card_ok(app: Router, cookie: &str, project_id: &str, title: &str) -> Value {
    let (status, _h, body) = post_json(
        app,
        "/api/cards",
        &json!({ "project_id": project_id, "title": title }),
        Some(cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card should succeed, got: {body}");
    body
}

/// Id/slug of a builtin-or-profile entry, tolerating objects or bare strings.
fn entry_id(entry: &Value) -> Option<String> {
    if let Some(s) = entry.as_str() {
        return Some(s.to_owned());
    }
    entry["id"]
        .as_str()
        .or_else(|| entry["slug"].as_str())
        .map(str::to_owned)
}

fn agent_path(project_dir: &Path, slug: &str) -> PathBuf {
    project_dir.join(".opencode").join("agents").join(format!("{slug}.md"))
}

// ---------------------------------------------------------------------------
// 1. Create returns 201 profile
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_agent_returns_201_profile_with_expected_fields() {
    let (app, cookie, _root, _dir, project_id) = setup().await;

    let (status, _h, body) = post_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        &fast_coder_payload(),
        Some(&cookie),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert!(
        body["id"].is_string() && !body["id"].as_str().unwrap().is_empty(),
        "agent profile should have a non-empty string id, got: {body}"
    );
    assert_eq!(body["slug"], "fast-coder", "body: {body}");
    assert_eq!(body["provider_id"], "opencode-go", "body: {body}");
    assert_eq!(body["model_id"], "deepseek-v4.1-flash", "body: {body}");
    assert_eq!(body["variant"], "high", "body: {body}");
    assert_eq!(body["max_concurrent"], json!(2), "body: {body}");
    assert_eq!(body["enabled"], json!(true), "body: {body}");
    assert_eq!(body["tags"], json!(["rust"]), "body: {body}");
    let file_path = body["file_path"]
        .as_str()
        .unwrap_or_else(|| panic!("profile should have a string file_path, got: {body}"));
    assert!(
        file_path.replace('\\', "/").ends_with(".opencode/agents/fast-coder.md"),
        "file_path should end with .opencode/agents/fast-coder.md, got: {file_path}"
    );
}

// ---------------------------------------------------------------------------
// 2. Written file exists with expected content
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_agent_writes_md_file_with_expected_content() {
    let (app, cookie, _root, dir, project_id) = setup().await;
    let _profile = create_agent_ok(app, &cookie, &project_id, &fast_coder_payload()).await;

    let path = agent_path(&dir, "fast-coder");
    assert!(path.exists(), "agent file should exist at {}", path.display());
    let content = std::fs::read_to_string(&path).expect("agent file should be readable");

    assert!(content.contains("description:"), "file should contain 'description:', got:\n{content}");
    assert!(content.contains("Fast coder"), "file should contain 'Fast coder', got:\n{content}");
    assert!(
        content.contains("model: opencode-go/deepseek-v4.1-flash#high"),
        "file should contain 'model: opencode-go/deepseek-v4.1-flash#high', got:\n{content}"
    );
    assert!(content.contains("mode:"), "file should contain 'mode:', got:\n{content}");
    assert!(
        content.contains("Ship fast, run tests."),
        "file body should contain the system prompt, got:\n{content}"
    );
    assert!(content.contains("effect:"), "file should contain 'effect:' (permissions), got:\n{content}");
    assert!(content.contains("#ff0000"), "file should contain the color #ff0000, got:\n{content}");
}

// ---------------------------------------------------------------------------
// 3. Permission presets
// ---------------------------------------------------------------------------

#[tokio::test]
async fn permission_presets_readonly_denies_full_accepted_bogus_400() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    // readonly -> file contains "deny" for edit
    let readonly = json!({
        "slug": "readonly-coder",
        "description": "Read only coder",
        "permission_preset": "readonly"
    });
    let _profile = create_agent_ok(app.clone(), &cookie, &project_id, &readonly).await;
    let readonly_path = agent_path(&dir, "readonly-coder");
    assert!(readonly_path.exists(), "readonly agent file should exist at {}", readonly_path.display());
    let content = std::fs::read_to_string(&readonly_path).expect("readonly file should be readable");
    assert!(content.contains("deny"), "readonly file should contain 'deny', got:\n{content}");

    // full -> accepted
    let full = json!({
        "slug": "full-coder",
        "description": "Full coder",
        "permission_preset": "full"
    });
    let (status, _h, body) = post_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        &full,
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "full preset should be accepted, got: {body}");

    // bogus -> 400
    let bogus = json!({
        "slug": "bogus-coder",
        "description": "Bogus coder",
        "permission_preset": "bogus"
    });
    let (status, _h, _body) = post_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        &bogus,
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "bogus preset should be 400");
}

// ---------------------------------------------------------------------------
// 4. Validation: slug, duplicate, unknown project, unauthenticated
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_agent_invalid_slug_400_duplicate_409_unknown_project_404_unauth_401() {
    let (app, cookie, _root, _dir, project_id) = setup().await;

    // Invalid slug
    let (status, _h, _body) = post_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        &json!({ "slug": "Bad Slug!", "description": "Bad" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "invalid slug should be 400");

    // Duplicate slug in same project
    let _created = create_agent_ok(app.clone(), &cookie, &project_id, &fast_coder_payload()).await;
    let (status, _h, _body) = post_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        &fast_coder_payload(),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "duplicate slug should be 409");

    // Unknown project
    let unknown_project = Uuid::new_v4().to_string();
    let (status, _h, _body) = post_json(
        app.clone(),
        &format!("/api/projects/{unknown_project}/agents"),
        &json!({ "slug": "orphan-coder", "description": "Orphan" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown project should be 404");

    // Unauthenticated
    let (status, _h, _body) = post_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        &json!({ "slug": "anon-coder", "description": "Anon" }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "unauthenticated create should be 401");
}

// ---------------------------------------------------------------------------
// 5. List agents + builtins
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_agents_contains_created_and_builtins() {
    let (app, cookie, _root, _dir, project_id) = setup().await;
    let _created = create_agent_ok(app.clone(), &cookie, &project_id, &fast_coder_payload()).await;

    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    let agents = body["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.agents should be an array, got: {body}"));
    assert!(
        agents.iter().any(|a| entry_id(a).as_deref() == Some("fast-coder")
            || a["slug"] == "fast-coder"),
        "agents should contain fast-coder, got: {body}"
    );

    let builtins = body["builtins"]
        .as_array()
        .unwrap_or_else(|| panic!("body.builtins should be an array, got: {body}"));
    let builtin_ids: Vec<String> = builtins.iter().filter_map(entry_id).collect();
    for expected in ["build", "plan", "general", "explore"] {
        assert!(
            builtin_ids.iter().any(|id| id == expected),
            "builtins should contain id '{expected}', got ids {builtin_ids:?} from: {body}"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. PATCH agent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patch_agent_updates_fields_and_unknown_agent_404() {
    let (app, cookie, _root, _dir, project_id) = setup().await;
    let created = create_agent_ok(app.clone(), &cookie, &project_id, &fast_coder_payload()).await;
    let agent_id = created["id"]
        .as_str()
        .unwrap_or_else(|| panic!("agent should have a string id, got: {created}"))
        .to_owned();

    let (status, _h, body) = patch_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents/{agent_id}"),
        &json!({ "enabled": false, "max_concurrent": 1, "tags": ["go"] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["enabled"], json!(false), "body: {body}");
    assert_eq!(body["max_concurrent"], json!(1), "body: {body}");
    assert_eq!(body["tags"], json!(["go"]), "body: {body}");

    let unknown_agent = Uuid::new_v4().to_string();
    let (status, _h, _body) = patch_json(
        app,
        &format!("/api/projects/{project_id}/agents/{unknown_agent}"),
        &json!({ "enabled": false }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "patching unknown agent should be 404");
}

// ---------------------------------------------------------------------------
// 7. DELETE agent removes file
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_agent_removes_profile_and_file_then_second_delete_404() {
    let (app, cookie, _root, dir, project_id) = setup().await;
    let created = create_agent_ok(app.clone(), &cookie, &project_id, &fast_coder_payload()).await;
    let agent_id = created["id"]
        .as_str()
        .unwrap_or_else(|| panic!("agent should have a string id, got: {created}"))
        .to_owned();

    let path = agent_path(&dir, "fast-coder");
    assert!(path.exists(), "agent file should exist before delete at {}", path.display());

    let (status, _h, body) = delete_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents/{agent_id}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body, json!({ "status": "ok" }), "body: {body}");

    let (status, _h, list) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {list}");
    let agents = list["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.agents should be an array, got: {list}"));
    assert!(
        !agents.iter().any(|a| entry_id(a).as_deref() == Some("fast-coder")
            || a["slug"] == "fast-coder"
            || a["id"] == agent_id),
        "deleted agent should no longer be listed, got: {list}"
    );

    assert!(!path.exists(), "agent file should be removed from disk after delete: {}", path.display());

    let (status, _h, _body) = delete_json(
        app,
        &format!("/api/projects/{project_id}/agents/{agent_id}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "second delete should be 404");
}

// ---------------------------------------------------------------------------
// 8. Card pinning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patch_card_pinned_agent_id_valid_ok_unknown_400() {
    let (app, cookie, _root, _dir, project_id) = setup().await;
    let created = create_agent_ok(app.clone(), &cookie, &project_id, &fast_coder_payload()).await;
    let agent_id = created["id"]
        .as_str()
        .unwrap_or_else(|| panic!("agent should have a string id, got: {created}"))
        .to_owned();

    let card = create_card_ok(app.clone(), &cookie, &project_id, "Pin me").await;
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned();

    let (status, _h, body) = patch_json(
        app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_id": agent_id }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["pinned_agent_id"], json!(agent_id), "body: {body}");

    let unknown_agent = Uuid::new_v4().to_string();
    let (status, _h, _body) = patch_json(
        app,
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_id": unknown_agent }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "pinning unknown agent should be 400");
}

// ---------------------------------------------------------------------------
// Defaults: mode == "all" when omitted; steps null or >= 1
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_agent_minimal_defaults_mode_all_and_steps_sane() {
    let (app, cookie, _root, _dir, project_id) = setup().await;

    let minimal = json!({ "slug": "minimal-agent", "description": "Minimal agent" });
    let profile = create_agent_ok(app.clone(), &cookie, &project_id, &minimal).await;
    assert_eq!(profile["mode"], "all", "default mode should be \"all\", got: {profile}");
    let steps = &profile["steps"];
    assert!(
        steps.is_null()
            || steps.as_i64().map(|n| n >= 1).unwrap_or(false),
        "steps should be null or >= 1 when omitted, got: {profile}"
    );

    // Explicit steps, when provided, are >= 1 (and mode is respected).
    let stepped = json!({
        "slug": "stepped-agent",
        "description": "Stepped agent",
        "mode": "primary",
        "steps": 3
    });
    let profile2 = create_agent_ok(app, &cookie, &project_id, &stepped).await;
    assert_eq!(profile2["mode"], "primary", "explicit mode should be respected, got: {profile2}");
    let steps2 = &profile2["steps"];
    assert!(
        steps2.as_i64().map(|n| n >= 1).unwrap_or(false),
        "steps should be >= 1 when provided, got: {profile2}"
    );
}

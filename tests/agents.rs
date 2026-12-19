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
    let path =
        std::env::temp_dir().join(format!("opencode-board-agents-{}.sqlite", Uuid::new_v4()));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("opencode-board-agents-root-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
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

/// Bootstrap admin + create one project under the temp root.
/// Returns `(app, cookie, project_root, project_dir, project_id)`.
async fn setup() -> (Router, String, PathBuf, PathBuf, String) {
    let root = temp_project_root();
    let mut config = Config::for_test(&temp_database_url());
    let app = build_app(config).await.expect("build_app should succeed");

    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "bootstrap should succeed, got: {body}"
    );
    let cookie = session_cookie_pair(&headers);

    let dir = project_dir(&root, "alpha");
    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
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
    // Agents are file-defined: write .opencode/agents/<slug>.md from the
    // payload, then list agents (which syncs files into the read-model).
    let (status, _h, projects) = get_json(app.clone(), "/api/projects", Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list projects should succeed, got: {projects}"
    );
    let directory = projects
        .as_array()
        .expect("projects array")
        .iter()
        .find(|p| p["id"].as_str() == Some(project_id))
        .and_then(|p| p["directory"].as_str())
        .expect("project directory")
        .to_owned();
    let slug = payload["slug"]
        .as_str()
        .expect("agent payload slug")
        .to_owned();
    let mut md = String::from("---\n");
    if let Some(v) = payload.get("description").and_then(Value::as_str) {
        md.push_str(&format!("description: {v}\n"));
    }
    if let Some(v) = payload.get("mode").and_then(Value::as_str) {
        md.push_str(&format!("mode: {v}\n"));
    }
    match (
        payload.get("provider_id").and_then(Value::as_str),
        payload.get("model_id").and_then(Value::as_str),
    ) {
        (Some(provider), Some(model)) => {
            let variant = payload.get("variant").and_then(Value::as_str).unwrap_or("");
            if variant.is_empty() {
                md.push_str(&format!("model: {provider}/{model}\n"));
            } else {
                md.push_str(&format!("model: {provider}/{model}#{variant}\n"));
            }
        }
        (None, Some(model)) => md.push_str(&format!("model: {model}\n")),
        _ => {}
    }
    if payload.get("enabled") == Some(&Value::Bool(false)) {
        md.push_str("disable: true\n");
    }
    if let Some(v) = payload.get("max_concurrent").and_then(Value::as_i64) {
        md.push_str(&format!("max_concurrent: {v}\n"));
    }
    if let Some(v) = payload.get("color").and_then(Value::as_str) {
        md.push_str(&format!("color: {v}\n"));
    }
    if let Some(v) = payload.get("steps").and_then(Value::as_i64) {
        md.push_str(&format!("steps: {v}\n"));
    }
    md.push_str("---\n\n");
    if let Some(system) = payload.get("system").and_then(Value::as_str) {
        md.push_str(system);
        md.push('\n');
    }
    let agents_dir = std::path::Path::new(&directory)
        .join(".opencode")
        .join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(agents_dir.join(format!("{slug}.md")), md)
        .expect("agent file should be writable");
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list agents should succeed, got: {body}"
    );
    body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| a["slug"].as_str() == Some(slug.as_str()))
        .cloned()
        .unwrap_or_else(|| panic!("file-defined agent {slug} should be listed, got: {body}"))
}

async fn create_card_ok(app: Router, cookie: &str, project_id: &str, title: &str) -> Value {
    let (status, _h, body) = post_json(
        app,
        "/api/cards",
        &json!({ "project_id": project_id, "title": title }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {body}"
    );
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

// ---------------------------------------------------------------------------
// 1. Create returns 201 profile
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_agent_endpoint_is_gone_and_writes_no_file() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    for payload in [
        fast_coder_payload(),
        json!({ "slug": "Bad Slug!" }),
        json!({ "slug": "fast-coder", "overwrite": true }),
        json!({ "slug": "x", "permission_preset": "bogus" }),
    ] {
        let (status, _h, body) = post_json(
            app.clone(),
            &format!("/api/projects/{project_id}/agents"),
            &payload,
            Some(&cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::GONE,
            "POST agent should be a 410 stub for {payload}, got: {body}"
        );
    }
    // Unauthenticated still 401 (auth runs before the stub).
    let (status, _h, _body) = post_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        &fast_coder_payload(),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated create should be 401"
    );

    assert!(
        !dir.join(".opencode")
            .join("agents")
            .join("fast-coder.md")
            .exists(),
        "410 create stub must not write an agent file"
    );
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list: {body}");
    assert_eq!(
        body["agents"].as_array().expect("agents array").len(),
        0,
        "410 create stub must not add agents, got: {body}"
    );
}

#[tokio::test]
async fn patch_clone_delete_import_endpoints_are_gone_and_file_untouched() {
    let (app, cookie, _root, dir, project_id) = setup().await;
    let created = create_agent_ok(app.clone(), &cookie, &project_id, &fast_coder_payload()).await;
    let agent_id = created["id"].as_str().expect("agent id").to_owned();
    let file_path = dir.join(".opencode").join("agents").join("fast-coder.md");
    let before = std::fs::read_to_string(&file_path).expect("agent file readable");

    let mut attempts: Vec<(StatusCode, Value)> = Vec::new();
    let r = patch_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents/{agent_id}"),
        &json!({ "description": "patched", "enabled": false, "permission_preset": "readonly" }),
        Some(&cookie),
    )
    .await;
    attempts.push((r.0, r.2));
    let r = post_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents/{agent_id}/clone"),
        &json!({ "slug": "fast-coder-copy" }),
        Some(&cookie),
    )
    .await;
    attempts.push((r.0, r.2));
    let r = post_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents/from-opencode"),
        &json!({ "slug": "fast-coder" }),
        Some(&cookie),
    )
    .await;
    attempts.push((r.0, r.2));
    let r = delete_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents/{agent_id}"),
        Some(&cookie),
    )
    .await;
    attempts.push((r.0, r.2));
    for (status, body) in attempts {
        assert_eq!(
            status,
            StatusCode::GONE,
            "agent write should be 410, got: {body}"
        );
    }

    assert_eq!(
        std::fs::read_to_string(&file_path).expect("agent file readable"),
        before,
        "410 write stubs must not modify the agent file"
    );
    assert!(
        !dir.join(".opencode")
            .join("agents")
            .join("fast-coder-copy.md")
            .exists(),
        "410 clone stub must not write a copy"
    );

    let (status, _h, listed) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list: {listed}");
    let agent = listed["agents"].as_array().expect("agents array")[0].clone();
    assert_eq!(agent["description"], "Fast coder", "unchanged: {listed}");
    assert_eq!(agent["enabled"], true, "unchanged: {listed}");
}

#[tokio::test]
async fn file_defined_agent_has_no_preset_or_source_and_file_is_verbatim() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    let agents_dir = dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir");
    let content = "---\ndescription: Fine grained\nmode: subagent\nmodel: opencode-go/deepseek-v4.1-flash#high\npermissions:\n  - action: \"*\"\n    resource: \"*\"\n    effect: \"deny\"\n  - action: \"edit\"\n    resource: \"*\"\n    effect: \"deny\"\n  - action: \"read\"\n    resource: \"*\"\n    effect: \"allow\"\n  - action: \"shell\"\n    resource: \"git *\"\n    effect: \"allow\"\n---\n\nBody prompt.\n";
    let path = agents_dir.join("fine-grained.md");
    std::fs::write(&path, content).expect("write agent file");

    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list: {body}");
    let agent = body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| a["slug"] == "fine-grained")
        .unwrap_or_else(|| panic!("fine-grained agent listed, got: {body}"))
        .clone();
    assert_eq!(agent["description"], "Fine grained");
    assert_eq!(agent["provider_id"], "opencode-go");
    assert_eq!(agent["model_id"], "deepseek-v4.1-flash");
    assert_eq!(agent["variant"], "high");
    assert_eq!(agent["file_path"], json!(path.display().to_string()));
    assert!(
        agent.get("permission_preset").is_none(),
        "no preset in payload: {agent}"
    );
    assert!(
        agent.get("source").is_none(),
        "no source in payload: {agent}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("agent file readable"),
        content,
        "resync must never rewrite (clobber) fine-grained file permissions"
    );
}

#[tokio::test]
async fn editing_file_to_disable_agent_takes_effect_on_resync() {
    let (app, cookie, _root, dir, project_id) = setup().await;
    let created = create_agent_ok(app.clone(), &cookie, &project_id, &fast_coder_payload()).await;
    let agent_id = created["id"].as_str().expect("agent id").to_owned();
    assert_eq!(created["enabled"], true, "starts enabled: {created}");

    let path = dir.join(".opencode").join("agents").join("fast-coder.md");
    let edited = std::fs::read_to_string(&path).expect("agent file").replace(
        "description: Fast coder",
        "description: Fast coder\ndisable: true",
    );
    std::fs::write(&path, edited).expect("rewrite agent file");

    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list: {body}");
    let agent = body["agents"].as_array().expect("agents array")[0].clone();
    assert_eq!(
        agent["id"],
        json!(agent_id),
        "id stable across file edits: {body}"
    );
    assert_eq!(
        agent["enabled"], false,
        "disable:true in file disables on resync: {body}"
    );
}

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
        agents
            .iter()
            .any(|a| entry_id(a).as_deref() == Some("fast-coder") || a["slug"] == "fast-coder"),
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
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "pinning unknown agent should be 400"
    );
}

#[tokio::test]
async fn create_agent_minimal_defaults_mode_all_and_steps_sane() {
    let (app, cookie, _root, _dir, project_id) = setup().await;

    let minimal = json!({ "slug": "minimal-agent", "description": "Minimal agent" });
    let profile = create_agent_ok(app.clone(), &cookie, &project_id, &minimal).await;
    assert_eq!(
        profile["mode"], "all",
        "default mode should be \"all\", got: {profile}"
    );
    let steps = &profile["steps"];
    assert!(
        steps.is_null() || steps.as_i64().map(|n| n >= 1).unwrap_or(false),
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
    assert_eq!(
        profile2["mode"], "primary",
        "explicit mode should be respected, got: {profile2}"
    );
    let steps2 = &profile2["steps"];
    assert!(
        steps2.as_i64().map(|n| n >= 1).unwrap_or(false),
        "steps should be >= 1 when provided, got: {profile2}"
    );
}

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
        "opencode-board-agent-files-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-agent-files-root-{}",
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

async fn get_text(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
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

fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{uri} should contain all of {needles:?}; missing: {missing:?} (body is {} chars)",
        body.chars().count()
    );
}

/// Bootstrap admin + create one project under the temp root.
/// Returns `(app, cookie, project_root, project_dir, project_id)`.
async fn setup() -> (Router, String, PathBuf, PathBuf, String) {
    let root = temp_project_root();
    let config = Config::for_test(&temp_database_url());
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

fn agents_dir(project_dir: &Path) -> PathBuf {
    project_dir.join(".opencode").join("agents")
}

fn write_agent_file(project_dir: &Path, slug: &str, content: &str) -> PathBuf {
    let dir = agents_dir(project_dir);
    std::fs::create_dir_all(&dir).expect("agents dir should be creatable");
    let path = dir.join(format!("{slug}.md"));
    std::fs::write(&path, content).expect("agent file should be writable");
    path
}

fn find_agent<'a>(agents: &'a [Value], slug: &str) -> Option<&'a Value> {
    agents.iter().find(|a| a["slug"].as_str() == Some(slug))
}

fn find_agent_file<'a>(agent_files: &'a [Value], slug: &str) -> Option<&'a Value> {
    agent_files
        .iter()
        .find(|a| a["slug"].as_str() == Some(slug))
}

fn tdd_go_tester_md() -> &'static str {
    r#"---
description: RED phase TDD tester
mode: subagent
model: opencode-go/iceman-contributor-free#high
permissions:
  - action: "*"
    resource: "*"
    effect: "allow"
  - action: "shell"
    resource: "git commit *"
    effect: "deny"
---

You are the RED phase. Write one failing test.
"#
}

fn plain_md() -> &'static str {
    r#"---
description: Plain helper agent
---

Just help out.
"#
}

#[tokio::test]
async fn file_defined_agents_appear_in_list_with_parsed_fields_and_can_be_pinned() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    let tester_path = write_agent_file(&dir, "tdd-go-tester", tdd_go_tester_md());
    let plain_path = write_agent_file(&dir, "plain", plain_md());

    let (status, _h, body) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list agents should succeed, got: {body}"
    );

    let agents = body["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("agents should be an array, got: {body}"));
    let agent_files = body["agent_files"]
        .as_array()
        .unwrap_or_else(|| panic!("agent_files should be an array, got: {body}"));

    let tester = find_agent(agents, "tdd-go-tester")
        .unwrap_or_else(|| panic!("tdd-go-tester should be present in agents, got: {body}"));
    let plain = find_agent(agents, "plain")
        .unwrap_or_else(|| panic!("plain should be present in agents, got: {body}"));

    // No board/file duality or preset survives in the payload: agents
    // are file-defined, full stop.
    for agent in agents {
        let slug = agent["slug"].as_str().unwrap_or("<missing>");
        assert!(
            agent.get("source").is_none(),
            "agent {slug} should have no source field, got: {body}"
        );
        assert!(
            agent.get("permission_preset").is_none(),
            "agent {slug} should have no permission_preset field, got: {body}"
        );
        assert!(
            agent["orphaned"].is_boolean(),
            "agent {slug} should have boolean orphaned, got: {body}"
        );
        assert!(
            agent["file_path"].is_string(),
            "agent {slug} should carry its defining file_path, got: {body}"
        );
    }
    assert_eq!(
        tester["orphaned"],
        json!(false),
        "tdd-go-tester orphaned, got: {body}"
    );
    assert_eq!(
        tester["description"], "RED phase TDD tester",
        "tdd-go-tester description, got: {body}"
    );
    assert_eq!(
        tester["mode"], "subagent",
        "tdd-go-tester mode, got: {body}"
    );
    assert_eq!(
        tester["provider_id"], "opencode-go",
        "tdd-go-tester provider_id, got: {body}"
    );
    assert_eq!(
        tester["model_id"], "iceman-contributor-free",
        "tdd-go-tester model_id, got: {body}"
    );
    assert_eq!(
        tester["variant"], "high",
        "tdd-go-tester variant, got: {body}"
    );
    let system = tester["system"]
        .as_str()
        .unwrap_or_else(|| panic!("tdd-go-tester system should be a string, got: {body}"));
    assert!(
        system.contains("You are the RED phase. Write one failing test."),
        "tdd-go-tester system should contain the trimmed body, got system={system:?} full={body}"
    );
    assert!(
        !system.starts_with('\n') && !system.ends_with('\n'),
        "tdd-go-tester system should be trimmed of leading/trailing newlines, got system={system:?} full={body}"
    );
    assert!(
        tester["id"]
            .as_str()
            .map(|s| !s.is_empty())
            .unwrap_or(false),
        "tdd-go-tester should have a non-empty id, got: {body}"
    );

    assert_eq!(
        plain["file_path"].as_str(),
        Some(plain_path.to_string_lossy().as_ref()),
        "plain file_path, got: {body}"
    );
    assert_eq!(
        plain["orphaned"],
        json!(false),
        "plain orphaned, got: {body}"
    );
    assert_eq!(
        plain["description"], "Plain helper agent",
        "plain description, got: {body}"
    );

    // agent_files entries
    let tester_file = find_agent_file(agent_files, "tdd-go-tester")
        .unwrap_or_else(|| panic!("tdd-go-tester should be in agent_files, got: {body}"));
    let plain_file = find_agent_file(agent_files, "plain")
        .unwrap_or_else(|| panic!("plain should be in agent_files, got: {body}"));
    assert_eq!(
        tester_file["status"], "synced",
        "tdd-go-tester file status, got: {body}"
    );
    assert!(
        tester_file["error"].is_null(),
        "tdd-go-tester file error should be null, got: {body}"
    );
    assert_eq!(
        tester_file["file_path"].as_str(),
        Some(tester_path.to_string_lossy().as_ref()),
        "tdd-go-tester file_path should be absolute path, got: {body}"
    );
    assert_eq!(
        plain_file["status"], "synced",
        "plain file status, got: {body}"
    );
    assert!(
        plain_file["error"].is_null(),
        "plain file error should be null, got: {body}"
    );
    assert_eq!(
        plain_file["file_path"].as_str(),
        Some(plain_path.to_string_lossy().as_ref()),
        "plain file_path should be absolute path, got: {body}"
    );

    // Pin/assign visibility: PATCH a card's pinned_agent_id to the tdd-go-tester DB id.
    let tester_id = tester["id"]
        .as_str()
        .unwrap_or_else(|| panic!("tdd-go-tester should have id, got: {body}"))
        .to_owned();
    let (status, _h, card) = post_json(
        app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": "Pin target" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {card}"
    );
    let card_id = card["id"].as_str().expect("card id").to_owned();
    let (status, _h, patched) = patch_json(
        app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_id": tester_id }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "pinning file-defined agent should succeed (agent must be visible/assignable), got: {patched}"
    );
    assert_eq!(
        patched["pinned_agent_id"].as_str(),
        Some(tester_id.as_str()),
        "pinned_agent_id should echo the file-defined agent id, got: {patched}"
    );
}

#[tokio::test]
async fn file_edits_are_reflected_on_reload_without_duplicates() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    write_agent_file(&dir, "tdd-go-tester", tdd_go_tester_md());

    let (status, _h, first) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "first list should succeed, got: {first}"
    );
    let first_agents = first["agents"]
        .as_array()
        .expect("agents array on first list");
    let first_agent = find_agent(first_agents, "tdd-go-tester")
        .unwrap_or_else(|| panic!("tdd-go-tester should exist on first list, got: {first}"));
    let first_id = first_agent["id"].as_str().expect("first id").to_owned();
    assert_eq!(
        first_agent["description"], "RED phase TDD tester",
        "first description, got: {first}"
    );
    assert_eq!(
        first_agent["variant"], "high",
        "first variant, got: {first}"
    );

    // Rewrite the file with changed description, model variant and body.
    let updated = r#"---
description: RED phase TDD tester v2
mode: subagent
model: opencode-go/iceman-contributor-free#low
permissions:
  - action: "*"
    resource: "*"
    effect: "allow"
---

Updated body prompt.
"#;
    write_agent_file(&dir, "tdd-go-tester", updated);

    let (status, _h, second) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "second list should succeed, got: {second}"
    );
    let second_agents = second["agents"]
        .as_array()
        .expect("agents array on second list");
    let matches: Vec<&Value> = second_agents
        .iter()
        .filter(|a| a["slug"].as_str() == Some("tdd-go-tester"))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "there should be exactly one tdd-go-tester agent after reload (no duplicates), got: {second}"
    );
    let second_agent = matches[0];
    assert_eq!(
        second_agent["id"].as_str(),
        Some(first_id.as_str()),
        "agent id should be stable across file edits, got: {second}"
    );
    assert_eq!(
        second_agent["description"], "RED phase TDD tester v2",
        "description should reflect edited file, got: {second}"
    );
    assert_eq!(
        second_agent["variant"], "low",
        "variant should reflect edited file, got: {second}"
    );
    let system = second_agent["system"].as_str().unwrap_or("");
    assert!(
        system.contains("Updated body prompt."),
        "system/body should reflect edited file, got system={system:?} full={second}"
    );
    assert_eq!(
        second_agent["provider_id"], "opencode-go",
        "provider_id should remain parsed, got: {second}"
    );
    assert_eq!(
        second_agent["model_id"], "iceman-contributor-free",
        "model_id should remain parsed, got: {second}"
    );
}

#[tokio::test]
async fn deleted_file_surfaces_orphan_and_keeps_row() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    let path = write_agent_file(&dir, "tdd-go-tester", tdd_go_tester_md());

    let (status, _h, first) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "first list should succeed, got: {first}"
    );
    let first_agents = first["agents"]
        .as_array()
        .expect("agents array on first list");
    let first_agent = find_agent(first_agents, "tdd-go-tester")
        .unwrap_or_else(|| panic!("tdd-go-tester should exist before deletion, got: {first}"));
    let first_id = first_agent["id"].as_str().expect("first id").to_owned();
    assert_eq!(
        first_agent["orphaned"],
        json!(false),
        "should not be orphaned while file exists, got: {first}"
    );

    std::fs::remove_file(&path).expect("agent file should be deletable");
    assert!(!path.exists(), "file should be gone");

    let (status, _h, second) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "second list should succeed after file deletion, got: {second}"
    );
    let second_agents = second["agents"]
        .as_array()
        .expect("agents array on second list");
    let second_agent = find_agent(second_agents, "tdd-go-tester").unwrap_or_else(|| {
        panic!("tdd-go-tester DB row should be KEPT after file deletion (orphaned), got: {second}")
    });
    assert_eq!(
        second_agent["id"].as_str(),
        Some(first_id.as_str()),
        "orphaned row should keep the same DB id, got: {second}"
    );
    assert_eq!(
        second_agent["orphaned"],
        json!(true),
        "deleted file should surface as orphaned:true, got: {second}"
    );
    assert!(
        second_agent.get("source").is_none(),
        "orphaned row should have no source field, got: {second}"
    );
}

#[tokio::test]
async fn malformed_file_reports_error_without_breaking_list() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    write_agent_file(
        &dir,
        "good-agent",
        r#"---
description: Good agent
mode: subagent
---

Good body.
"#,
    );
    // No frontmatter at all.
    write_agent_file(
        &dir,
        "no-frontmatter",
        "this is just plain text with no frontmatter\n",
    );
    // Unterminated frontmatter (missing closing ---).
    write_agent_file(
        &dir,
        "unterminated",
        r#"---
description: Broken
mode: subagent
this never closes
"#,
    );

    let (status, _h, body) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list should succeed (200) even with malformed agent files, got: {body}"
    );

    let agents = body["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("agents should be an array, got: {body}"));
    let agent_files = body["agent_files"]
        .as_array()
        .unwrap_or_else(|| panic!("agent_files should be an array, got: {body}"));

    // Good agent is present and synced.
    let good = find_agent(agents, "good-agent").unwrap_or_else(|| {
        panic!("good-agent should be present despite other malformed files, got: {body}")
    });
    assert!(
        good.get("source").is_none(),
        "good-agent should have no source, got: {body}"
    );
    assert_eq!(
        good["description"], "Good agent",
        "good-agent description, got: {body}"
    );

    let good_file = find_agent_file(agent_files, "good-agent")
        .unwrap_or_else(|| panic!("good-agent should be in agent_files, got: {body}"));
    assert_eq!(
        good_file["status"], "synced",
        "good-agent file status, got: {body}"
    );
    assert!(
        good_file["error"].is_null(),
        "good-agent file error should be null, got: {body}"
    );

    // Malformed files: reported as errors, no DB rows created.
    for bad_slug in ["no-frontmatter", "unterminated"] {
        let bad_file = find_agent_file(agent_files, bad_slug)
            .unwrap_or_else(|| panic!("{bad_slug} should be reported in agent_files, got: {body}"));
        assert_eq!(
            bad_file["status"], "error",
            "{bad_slug} should have status=error, got: {body}"
        );
        let err = &bad_file["error"];
        assert!(
            err.is_string() && !err.as_str().unwrap_or("").is_empty(),
            "{bad_slug} should have a non-null, non-empty error string, got: {body}"
        );
        let bad_agent = find_agent(agents, bad_slug);
        assert!(
            bad_agent.is_none(),
            "no agent DB row should exist for malformed file {bad_slug}, got: {body}"
        );
    }
}

#[tokio::test]
async fn manual_sync_endpoint_picks_up_new_file() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    // Initial sync/list with no files.
    let (status, _h, empty) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "initial list should succeed, got: {empty}"
    );

    // Write a new agent file after the initial list.
    write_agent_file(
        &dir,
        "late-agent",
        r#"---
description: Added later
mode: subagent
---

Late body.
"#,
    );

    let (status, _h, sync_body) = request_json(
        app.clone(),
        "POST",
        &format!("/api/projects/{project_id}/agents/sync"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "POST /agents/sync should return 200, got status={status} body={sync_body}"
    );
    let created = sync_body["created"]
        .as_i64()
        .unwrap_or_else(|| panic!("sync response should have numeric 'created', got: {sync_body}"));
    assert!(
        created >= 1,
        "sync should report created >= 1 for the new file, got: {sync_body}"
    );
    assert!(
        sync_body["updated"].is_number(),
        "sync response should have numeric 'updated', got: {sync_body}"
    );
    assert!(
        sync_body["errors"].is_array(),
        "sync response should have 'errors' array, got: {sync_body}"
    );
    assert!(
        sync_body["orphaned"].is_array(),
        "sync response should have 'orphaned' array, got: {sync_body}"
    );

    // Subsequent GET lists the agent.
    let (status, _h, listed) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list after sync should succeed, got: {listed}"
    );
    let agents = listed["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("agents should be an array, got: {listed}"));
    let late = find_agent(agents, "late-agent")
        .unwrap_or_else(|| panic!("late-agent should be listed after sync, got: {listed}"));
    assert!(
        late.get("source").is_none(),
        "late-agent should have no source, got: {listed}"
    );
    assert_eq!(
        late["description"], "Added later",
        "late-agent description, got: {listed}"
    );
    let system = late["system"].as_str().unwrap_or("");
    assert!(
        system.contains("Late body."),
        "late-agent system should contain body, got system={system:?} full={listed}"
    );
}

#[tokio::test]
async fn agents_ui_is_read_only_directory_with_sync_and_file_errors() {
    let config = Config::for_test(&temp_database_url());
    let app = build_app(config).await.expect("build_app should succeed");

    let app_js = get_ok_text(app.clone(), "/app.js").await;
    assert_contains_all(
        &app_js,
        "GET /app.js",
        &[
            "agent-file-path",
            "orphaned",
            "agent-file-error",
            "/agents/sync",
        ],
    );
    for forbidden in [
        "create-agent-form",
        "agent-permission-preset",
        "permission_preset",
        "agents/from-opencode",
        "/clone",
        "agent-clone-btn",
        "agent-edit-btn",
    ] {
        assert!(
            !app_js.contains(forbidden),
            "app.js must not offer board agent mutation via {forbidden}"
        );
    }

    let index = get_ok_text(app, "/").await;
    assert_contains_all(&index, "GET /", &["agents-sync-btn", ".opencode/agents"]);
    assert!(
        !index.contains("create-agent-form"),
        "index must not contain a create/edit agent form"
    );
    assert!(
        !index.contains("agent-permission-preset"),
        "index must not contain a permission preset picker"
    );
}

#[tokio::test]
async fn board_agent_write_endpoints_are_gone_and_never_touch_files() {
    let (app, cookie, _root, dir, project_id) = setup().await;
    let path = write_agent_file(&dir, "file-agent", plain_md());
    let before = std::fs::read_to_string(&path).expect("agent file readable");

    // Listing/syncing is read-only ingestion: file content unchanged.
    let (status, _h, _body) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _h, _sync) = request_json(
        app.clone(),
        "POST",
        &format!("/api/projects/{project_id}/agents/sync"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        std::fs::read_to_string(&path).expect("agent file readable"),
        before,
        "listing/syncing must never write an agent file"
    );

    let (status, _h, listed) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list: {listed}");
    let agent_id = listed["agents"][0]["id"]
        .as_str()
        .expect("agent id")
        .to_owned();

    for (method, uri, payload) in [
        (
            "POST",
            format!("/api/projects/{project_id}/agents"),
            json!({ "slug": "nope", "description": "x" }),
        ),
        (
            "POST",
            format!("/api/projects/{project_id}/agents/from-opencode"),
            json!({ "slug": "file-agent" }),
        ),
        (
            "POST",
            format!("/api/projects/{project_id}/agents/{agent_id}/clone"),
            json!({ "slug": "file-agent-copy" }),
        ),
        (
            "PATCH",
            format!("/api/projects/{project_id}/agents/{agent_id}"),
            json!({ "description": "changed" }),
        ),
    ] {
        let (status, _h, body) =
            request_json(app.clone(), method, &uri, Some(&cookie), Some(&payload)).await;
        assert_eq!(
            status,
            StatusCode::GONE,
            "{method} {uri} should be a 410 stub, got: {body}"
        );
    }
    let (status, _h, body) = request_json(
        app.clone(),
        "DELETE",
        &format!("/api/projects/{project_id}/agents/{agent_id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::GONE,
        "DELETE agent should be 410, got: {body}"
    );

    assert_eq!(
        std::fs::read_to_string(&path).expect("agent file readable"),
        before,
        "gone write endpoints must not modify the agent file"
    );
    assert!(
        !agents_dir(&dir).join("nope.md").exists(),
        "board create stub must not write a new agent file"
    );
    assert!(
        !agents_dir(&dir).join("file-agent-copy.md").exists(),
        "board clone stub must not write a new agent file"
    );
}

// ---------------------------------------------------------------------------
// Per-agent max_concurrent: default 3, positive caps, unlimited sentinel,
// invalid rejection, and API/UI serialization.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn max_concurrent_defaults_to_three_and_preserves_positive_values() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    write_agent_file(
        &dir,
        "default-cap",
        r#"---
description: No max_concurrent key
mode: primary
---

Default cap body.
"#,
    );
    write_agent_file(
        &dir,
        "five-cap",
        r#"---
description: Five concurrent
mode: primary
max_concurrent: 5
---

Five cap body.
"#,
    );

    let (status, _h, body) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list agents should succeed, got: {body}"
    );
    let agents = body["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("agents should be an array, got: {body}"));

    let default_cap = find_agent(agents, "default-cap")
        .unwrap_or_else(|| panic!("default-cap should be listed, got: {body}"));
    assert_eq!(
        default_cap["max_concurrent"],
        json!(3),
        "absent max_concurrent must default to 3, got: {body}"
    );
    assert_eq!(
        default_cap["max_concurrent_unlimited"],
        json!(false),
        "absent max_concurrent must not be reported as unlimited, got: {body}"
    );

    let five_cap = find_agent(agents, "five-cap")
        .unwrap_or_else(|| panic!("five-cap should be listed, got: {body}"));
    assert_eq!(
        five_cap["max_concurrent"],
        json!(5),
        "positive max_concurrent must be preserved, got: {body}"
    );
    assert_eq!(
        five_cap["max_concurrent_unlimited"],
        json!(false),
        "positive max_concurrent must not be reported as unlimited, got: {body}"
    );

    let agent_files = body["agent_files"]
        .as_array()
        .unwrap_or_else(|| panic!("agent_files should be an array, got: {body}"));
    for slug in ["default-cap", "five-cap"] {
        let entry = find_agent_file(agent_files, slug)
            .unwrap_or_else(|| panic!("{slug} should be in agent_files, got: {body}"));
        assert_eq!(
            entry["status"], "synced",
            "{slug} should sync cleanly, got: {body}"
        );
    }
}

#[tokio::test]
async fn max_concurrent_unlimited_sentinels_serialize_as_unlimited() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    let cases = [
        ("unlimited-word", "max_concurrent: unlimited"),
        ("unlimited-upper", "max_concurrent: UNLIMITED"),
        ("zero", "max_concurrent: 0"),
        ("null", "max_concurrent: null"),
    ];
    for (slug, line) in cases {
        write_agent_file(
            &dir,
            slug,
            &format!("---\ndescription: {slug}\nmode: primary\n{line}\n---\n\n{slug} body.\n"),
        );
    }

    let (status, _h, body) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list agents should succeed, got: {body}"
    );
    let agents = body["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("agents should be an array, got: {body}"));
    for (slug, _) in cases {
        let agent = find_agent(agents, slug)
            .unwrap_or_else(|| panic!("{slug} should be listed, got: {body}"));
        assert_eq!(
            agent["max_concurrent"],
            json!(0),
            "{slug} unlimited sentinel must serialize as 0, got: {body}"
        );
        assert_eq!(
            agent["max_concurrent_unlimited"],
            json!(true),
            "{slug} must serialize max_concurrent_unlimited=true, got: {body}"
        );
    }
    let agent_files = body["agent_files"]
        .as_array()
        .unwrap_or_else(|| panic!("agent_files should be an array, got: {body}"));
    for (slug, _) in cases {
        let entry = find_agent_file(agent_files, slug)
            .unwrap_or_else(|| panic!("{slug} should be in agent_files, got: {body}"));
        assert_eq!(
            entry["status"], "synced",
            "{slug} should sync cleanly, got: {body}"
        );
    }
}

#[tokio::test]
async fn max_concurrent_invalid_values_are_rejected_with_file_error() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    write_agent_file(
        &dir,
        "good",
        "---\ndescription: Good\nmode: primary\nmax_concurrent: 2\n---\n\nGood body.\n",
    );
    write_agent_file(
        &dir,
        "negative",
        "---\ndescription: Negative\nmode: primary\nmax_concurrent: -1\n---\n\nNegative body.\n",
    );
    write_agent_file(
        &dir,
        "garbage",
        "---\ndescription: Garbage\nmode: primary\nmax_concurrent: lots\n---\n\nGarbage body.\n",
    );
    write_agent_file(
        &dir,
        "fractional",
        "---\ndescription: Fractional\nmode: primary\nmax_concurrent: 1.5\n---\n\nFractional body.\n",
    );

    let (status, _h, body) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list should succeed even with invalid max_concurrent files, got: {body}"
    );
    let agents = body["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("agents should be an array, got: {body}"));
    let agent_files = body["agent_files"]
        .as_array()
        .unwrap_or_else(|| panic!("agent_files should be an array, got: {body}"));

    let good =
        find_agent(agents, "good").unwrap_or_else(|| panic!("good should be listed, got: {body}"));
    assert_eq!(good["max_concurrent"], json!(2), "good cap, got: {body}");

    for slug in ["negative", "garbage", "fractional"] {
        let entry = find_agent_file(agent_files, slug)
            .unwrap_or_else(|| panic!("{slug} should be reported in agent_files, got: {body}"));
        assert_eq!(
            entry["status"], "error",
            "{slug} should be rejected with status=error, got: {body}"
        );
        let err = entry["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("max_concurrent"),
            "{slug} error should name max_concurrent, got: {body}"
        );
        assert!(
            find_agent(agents, slug).is_none(),
            "invalid max_concurrent must not create an agent row for {slug}, got: {body}"
        );
    }
}

#[tokio::test]
async fn max_concurrent_file_edit_updates_existing_row_between_finite_and_unlimited() {
    let (app, cookie, _root, dir, project_id) = setup().await;

    write_agent_file(
        &dir,
        "mutable",
        "---\ndescription: Mutable\nmode: primary\nmax_concurrent: 2\n---\n\nBody.\n",
    );
    let (status, _h, first) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "first list: {first}");
    let first_agents = first["agents"].as_array().expect("agents array");
    let first_agent = find_agent(first_agents, "mutable")
        .unwrap_or_else(|| panic!("mutable should be listed, got: {first}"));
    let first_id = first_agent["id"].as_str().expect("id").to_owned();
    assert_eq!(
        first_agent["max_concurrent"],
        json!(2),
        "initial finite cap, got: {first}"
    );

    write_agent_file(
        &dir,
        "mutable",
        "---\ndescription: Mutable\nmode: primary\nmax_concurrent: unlimited\n---\n\nBody.\n",
    );
    let (status, _h, second) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "second list: {second}");
    let second_agents = second["agents"].as_array().expect("agents array");
    let second_agent = find_agent(second_agents, "mutable")
        .unwrap_or_else(|| panic!("mutable should be listed, got: {second}"));
    assert_eq!(
        second_agent["id"].as_str(),
        Some(first_id.as_str()),
        "agent id should stay stable across max_concurrent edits, got: {second}"
    );
    assert_eq!(
        second_agent["max_concurrent"],
        json!(0),
        "edited unlimited cap should update the existing row, got: {second}"
    );
    assert_eq!(
        second_agent["max_concurrent_unlimited"],
        json!(true),
        "edited unlimited cap should flip max_concurrent_unlimited, got: {second}"
    );

    write_agent_file(
        &dir,
        "mutable",
        "---\ndescription: Mutable\nmode: primary\nmax_concurrent: 7\n---\n\nBody.\n",
    );
    let (status, _h, third) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "third list: {third}");
    let third_agents = third["agents"].as_array().expect("agents array");
    let third_agent = find_agent(third_agents, "mutable")
        .unwrap_or_else(|| panic!("mutable should be listed, got: {third}"));
    assert_eq!(
        third_agent["max_concurrent"],
        json!(7),
        "edited finite cap should update the existing row, got: {third}"
    );
    assert_eq!(
        third_agent["max_concurrent_unlimited"],
        json!(false),
        "edited finite cap should clear max_concurrent_unlimited, got: {third}"
    );
}

#[tokio::test]
async fn agents_ui_renders_max_concurrent_with_unlimited_label() {
    let config = Config::for_test(&temp_database_url());
    let app = build_app(config).await.expect("build_app should succeed");
    let app_js = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &app_js,
        "GET /app.js",
        &[
            "function agentMaxConcurrentLabel(agent)",
            "agent.max_concurrent_unlimited === true",
            r#"return "unlimited""#,
            r#"bits.push("max concurrent: " + agentMaxConcurrentLabel(agent))"#,
        ],
    );
}

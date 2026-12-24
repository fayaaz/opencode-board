//! Chat @-mention parity with the OpenCode TUI: the composer menu lists
//! skills first (upstream GET /api/skill), then agents, then files, each
//! with a right-aligned type tag (skill / agent / file).
//!
//! Server contract under test:
//! - GET /api/projects/{id}/opencode/skills proxies upstream GET /api/skill
//!   scoped to the project directory via the x-opencode-directory header
//!   (the same scoping /api/agent uses), tolerating {data:[...]} envelopes,
//!   bare arrays and an upstream 404 (an OpenCode without the skill API
//!   answers an empty list so the composer still offers agents/files).
//!   Unknown projects 404 without an upstream call and the route stays
//!   authenticated.
//!
//! Frontend contract (static needles + node/gjs harnesses over the
//! // BEGIN chat-mention-pure … // END chat-mention-pure block in
//! static/app.js):
//! - chatMentionItems resolves the project from the active session tab's
//!   card (the OPENCO-178 active-card fix), fetches skills and files, ranks
//!   suggestions skills → agents → files with prefix/substring/fuzzy
//!   matching, stably dedupes agents, keeps /api/fs/find file results and
//!   drops stale requests via chatMentionRequestSeq.
//! - chatComposerMenuItemElement renders each option's label, description
//!   and right-aligned type tag with textContent only (escape-safe),
//!   keeping the combobox/listbox ARIA contract and the "@name " insertion
//!   value; slash items render unchanged with no tag.

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

const MENTION_PURE_BEGIN: &str = "// BEGIN chat-mention-pure";
const MENTION_PURE_END: &str = "// END chat-mention-pure";

fn temp_database_url() -> (String, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-mention-skills-{}.sqlite",
        Uuid::new_v4()
    ));
    (format!("sqlite://{}?mode=rwc", path.display()), path)
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-chat-mention-root-{}",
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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SkillMode {
    #[default]
    Envelope,
    BareArray,
    NotFound,
}

#[derive(Default)]
struct FakeState {
    skill_mode: SkillMode,
    skill_requests: usize,
    skill_directories: Vec<String>,
    agent_requests: usize,
    find_queries: Vec<String>,
}

#[derive(Default)]
struct FakeSnapshot {
    skill_requests: usize,
    skill_directories: Vec<String>,
    agent_requests: usize,
    find_queries: Vec<String>,
}

fn fake_snapshot(state: &Arc<Mutex<FakeState>>) -> FakeSnapshot {
    let guard = state.lock().expect("fake state lock");
    FakeSnapshot {
        skill_requests: guard.skill_requests,
        skill_directories: guard.skill_directories.clone(),
        agent_requests: guard.agent_requests,
        find_queries: guard.find_queries.clone(),
    }
}

fn require_auth(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got == EXPECTED_AUTH {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        ))
    }
}

async fn fake_skill(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let directory = headers
        .get("x-opencode-directory")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let mut guard = state.lock().expect("fake state lock");
    guard.skill_requests += 1;
    guard.skill_directories.push(directory);
    match guard.skill_mode {
        SkillMode::Envelope => Ok(Json(json!({
            "data": [
                { "name": "review", "description": "Review changes" },
                { "name": "deploy", "description": "Deploy the project" }
            ]
        }))),
        SkillMode::BareArray => Ok(Json(json!([
            { "name": "review", "description": "Review changes" }
        ]))),
        SkillMode::NotFound => Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not found" })),
        )),
    }
}

async fn fake_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").agent_requests += 1;
    Ok(Json(json!({
        "data": [
            { "id": "build", "name": "Build", "description": "Build agent" }
        ]
    })))
}

async fn fake_fs_find(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .find_queries
        .push(params.get("query").cloned().unwrap_or_default());
    Ok(Json(json!({
        "data": [
            { "path": "src/lib.rs", "type": "file" },
            { "path": "src/main.rs", "type": "file" }
        ]
    })))
}

async fn spawn_fake_opencode(skill_mode: SkillMode) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        skill_mode,
        ..FakeState::default()
    }));
    let app = Router::new()
        .route("/api/skill", get(fake_skill))
        .route("/api/agent", get(fake_agent))
        .route("/api/fs/find", get(fake_fs_find))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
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

async fn get_text_no_auth(app: Router, uri: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let (status, _headers, bytes) = send(app, request).await;
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

struct Setup {
    app: Router,
    cookie: String,
    project_id: String,
    project_dir: String,
    fake: Arc<Mutex<FakeState>>,
    _db_path: PathBuf,
    _root: PathBuf,
}

async fn setup(skill_mode: SkillMode) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let dir_str = dir.display().to_string();
    let (db_url, db_path) = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode(skill_mode).await;

    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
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

    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir_str }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
    let project_id = project["id"].as_str().expect("project id").to_owned();
    let project_dir = project["directory"].as_str().unwrap_or(&dir_str).to_owned();

    Setup {
        app,
        cookie,
        project_id,
        project_dir,
        fake,
        _db_path: db_path,
        _root: root,
    }
}

// ---------------------------------------------------------------------------
// Backend: GET /api/projects/{id}/opencode/skills
// ---------------------------------------------------------------------------

#[tokio::test]
async fn skills_proxy_forwards_project_directory_and_returns_skills() {
    let s = setup(SkillMode::Envelope).await;
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/opencode/skills", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "skills proxy should succeed, got {status}: {body}"
    );
    let text = body.to_string();
    assert!(
        text.contains("review") && text.contains("deploy"),
        "upstream skills should pass through, got: {body}"
    );
    let snap = fake_snapshot(&s.fake);
    assert_eq!(
        snap.skill_requests, 1,
        "exactly one upstream /api/skill call expected: {}",
        snap.skill_requests
    );
    assert_eq!(
        snap.skill_directories,
        vec![s.project_dir.clone()],
        "upstream /api/skill must be scoped to the project directory via the x-opencode-directory header, got: {:?}",
        snap.skill_directories
    );
    assert_eq!(
        snap.agent_requests, 0,
        "the skills proxy must not call /api/agent: {:?}",
        snap.agent_requests
    );
    assert!(
        snap.find_queries.is_empty(),
        "the skills proxy must not call /api/fs/find: {:?}",
        snap.find_queries
    );
}

#[tokio::test]
async fn skills_proxy_tolerates_bare_array_upstream() {
    let s = setup(SkillMode::BareArray).await;
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/opencode/skills", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a bare-array upstream response should be tolerated, got {status}: {body}"
    );
    assert!(
        body.to_string().contains("review"),
        "bare-array skills should pass through, got: {body}"
    );
}

#[tokio::test]
async fn skills_proxy_tolerates_upstream_404_as_empty_list() {
    let s = setup(SkillMode::NotFound).await;
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/opencode/skills", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an upstream 404 (OpenCode without the skill API) must be tolerated so the composer still offers agents/files, got {status}: {body}"
    );
    let empty = body
        .get("data")
        .and_then(Value::as_array)
        .map(|a| a.is_empty())
        .unwrap_or(false)
        || body.as_array().map(|a| a.is_empty()).unwrap_or(false);
    assert!(
        empty,
        "a tolerated upstream 404 should answer an empty list, got: {body}"
    );
}

#[tokio::test]
async fn skills_proxy_unknown_project_is_404_without_upstream_call() {
    let s = setup(SkillMode::Envelope).await;
    let (status, _h, body) = get_json(
        s.app.clone(),
        "/api/projects/does-not-exist/opencode/skills",
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an unknown project should 404, got {status}: {body}"
    );
    assert_eq!(
        fake_snapshot(&s.fake).skill_requests,
        0,
        "no upstream call may happen for an unknown project"
    );
}

#[tokio::test]
async fn skills_proxy_requires_auth() {
    let s = setup(SkillMode::Envelope).await;
    let (status, _h, _body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/opencode/skills", s.project_id),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the skills proxy must stay authenticated, got {status}"
    );
    assert_eq!(
        fake_snapshot(&s.fake).skill_requests,
        0,
        "no upstream call may happen without auth"
    );
}

// ---------------------------------------------------------------------------
// Frontend: static contract
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_mention_menu_static_contract() {
    let s = setup(SkillMode::Envelope).await;

    let (status, js) = get_text_no_auth(s.app.clone(), "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should be 200");
    for needle in [
        MENTION_PURE_BEGIN,
        MENTION_PURE_END,
        "chatMentionMatchScore",
        "chatMentionTypeLabel",
        "chatMentionDedupeAgents",
        "chatMentionRankItems",
        "chatComposerMenuItemElement",
        "opencode/skills",
        "chat-composer-menu-kind",
    ] {
        assert!(
            js.contains(needle),
            "app.js should contain {needle}, got {} chars",
            js.chars().count()
        );
    }

    // chatMentionItems must resolve the project from the active session
    // tab's card (OPENCO-178 active-card fix), fetch skills + files, rank
    // through the pure helper and drop stale requests.
    let start = js
        .find("async function chatMentionItems")
        .unwrap_or_else(|| panic!("app.js should define chatMentionItems"));
    let rest = &js[start..];
    let end = rest.find("\nasync function").unwrap_or_else(|| {
        panic!("chatMentionItems should be followed by another async function")
    });
    let body = &rest[..end];
    for needle in [
        "activeSessionChatCardId",
        "opencode/skills",
        "opencode/files?q=",
        "chatMentionRankItems",
        "chatMentionRequestSeq",
    ] {
        assert!(
            body.contains(needle),
            "chatMentionItems should contain {needle}, got:\n{body}"
        );
    }

    let (status, css) = get_text_no_auth(s.app.clone(), "/style.css").await;
    assert_eq!(status, StatusCode::OK, "GET /style.css should be 200");
    assert!(
        css.contains(".chat-composer-menu-kind"),
        "style.css should style the right-aligned mention type tag"
    );
}

// ---------------------------------------------------------------------------
// Frontend: node/gjs harnesses over the extracted pure block
// ---------------------------------------------------------------------------

fn app_js_source() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    std::fs::read_to_string(&path).expect("static/app.js should be readable")
}

fn extract_block(source: &str, begin: &str, end: &str) -> Option<String> {
    let begin_at = source.find(begin)?;
    let body_start = begin_at + begin.len();
    let end_at = source[body_start..].find(end)? + body_start;
    Some(source[body_start..end_at].to_owned())
}

fn strip_gjs_log_prefix(stdout: &str) -> String {
    const PREFIX: &str = "Gjs-Console-Message: ";
    stdout
        .lines()
        .map(|line| {
            let Some(rest) = line.strip_prefix(PREFIX) else {
                return line.to_owned();
            };
            match rest.find(": ") {
                Some(index) => rest[index + 2..].to_owned(),
                None => line.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run a JS harness with node, falling back to gjs. Returns None only when
/// neither runner exists (mirroring tests/js_syntax.rs); a failing harness
/// panics with both streams.
fn run_js_script(prefix: &str, script: &str, expected_marker: &str) -> Option<String> {
    let path = std::env::temp_dir().join(format!("{prefix}-{}.js", Uuid::new_v4()));
    std::fs::write(&path, script).expect("harness script should be writable");
    for runtime in ["node", "gjs"] {
        match Command::new(runtime).arg(&path).output() {
            Ok(output) => {
                let raw_stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let raw_stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                let (stdout, stderr) = if runtime == "gjs" {
                    (
                        strip_gjs_log_prefix(&raw_stdout),
                        strip_gjs_log_prefix(&raw_stderr),
                    )
                } else {
                    (raw_stdout.clone(), raw_stderr.clone())
                };
                let combined = format!("{stdout}\n{stderr}");
                let _ = std::fs::remove_file(&path);
                assert!(
                    output.status.success() && combined.contains(expected_marker),
                    "JS harness ({runtime}) failed (status: {}):\nraw stdout:\n{raw_stdout}\nraw stderr:\n{raw_stderr}",
                    output.status
                );
                return Some(combined);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => panic!("failed to spawn runtime {runtime}: {e}"),
        }
    }
    let _ = std::fs::remove_file(&path);
    None
}

const MENTION_PURE_HARNESS: &str = r#"
(function () {
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }

  assertTrue(typeof chatMentionMatchScore === "function", "chatMentionMatchScore defined");
  assertTrue(typeof chatMentionTypeLabel === "function", "chatMentionTypeLabel defined");
  assertTrue(typeof chatMentionDedupeAgents === "function", "chatMentionDedupeAgents defined");
  assertTrue(typeof chatMentionRankItems === "function", "chatMentionRankItems defined");
  assertTrue(typeof chatComposerMenuItemElement === "function", "chatComposerMenuItemElement defined");

  // --- match scoring: prefix < substring < fuzzy, none excluded ---------
  assertEq(chatMentionMatchScore("review", "rev"), 0, "prefix scores 0");
  assertEq(chatMentionMatchScore("code review", "rev"), 1, "substring scores 1");
  assertEq(chatMentionMatchScore("r-e-v-i-e-w", "rev"), 2, "fuzzy subsequence scores 2");
  assertEq(chatMentionMatchScore("deploy", "rev"), -1, "no match scores -1");
  assertEq(chatMentionMatchScore("anything", ""), 0, "empty query matches all");
  assertEq(chatMentionMatchScore("Review", "REV"), 0, "matching is case-insensitive");
  assertEq(chatMentionMatchScore(null, "rev"), -1, "null text never matches a query");
  assertEq(chatMentionMatchScore("review", null), 0, "null query matches all");

  // --- type labels ------------------------------------------------------
  assertEq(chatMentionTypeLabel("skill"), "skill", "skill label");
  assertEq(chatMentionTypeLabel("AGENT"), "agent", "agent label lowercased");
  assertEq(chatMentionTypeLabel("file"), "file", "file label");
  assertEq(chatMentionTypeLabel("slash"), "", "slash items get no mention tag");
  assertEq(chatMentionTypeLabel(null), "", "null kind gets no tag");
  assertEq(chatMentionTypeLabel("weird"), "", "unknown kind gets no tag");

  // --- stable agent dedupe ----------------------------------------------
  var deduped = chatMentionDedupeAgents([
    { name: "build", description: "first" },
    { name: "Build", description: "duplicate case" },
    { name: "review", description: "third" },
    { name: "", description: "nameless dropped" },
    null
  ]);
  assertEq(
    deduped.map(function (a) { return a.name; }),
    ["build", "review"],
    "dedupe is stable, case-insensitive, first wins, nameless dropped"
  );
  assertEq(deduped[0].description, "first", "first occurrence wins");

  // --- TUI ordering: skills -> agents -> files ---------------------------
  var items = chatMentionRankItems({
    skills: [
      { name: "review", description: "Review changes" },
      { name: "deploy", description: "Deploy the project" }
    ],
    agents: [
      { name: "build", description: "Build agent" },
      { name: "Build", description: "duplicate" },
      { name: "review", description: "Review agent" }
    ],
    files: [
      { name: "src/lib.rs", description: "file" },
      { name: "docs/guide.md", description: "file" }
    ]
  }, "", 12);
  assertEq(
    items.map(function (i) { return i.kind; }),
    ["skill", "skill", "agent", "agent", "file", "file"],
    "groups ordered skills then agents then files"
  );
  assertEq(
    items.map(function (i) { return i.label; }),
    ["@review", "@deploy", "@build", "@review", "@src/lib.rs", "@docs/guide.md"],
    "labels and stable order within groups; duplicate agent removed"
  );
  assertEq(
    items.map(function (i) { return i.typeLabel; }),
    ["skill", "skill", "agent", "agent", "file", "file"],
    "every mention item carries its type tag"
  );
  items.forEach(function (i) {
    assertEq(i.value, i.label + " ", "insertion value is @name plus a trailing space");
  });

  // --- ranking within a group: prefix, substring, fuzzy ------------------
  var ranked = chatMentionRankItems({
    agents: [
      { name: "b-a-r", description: "" },
      { name: "foo bar", description: "" },
      { name: "bar", description: "" }
    ]
  }, "bar", 12);
  assertEq(
    ranked.map(function (i) { return i.label; }),
    ["@bar", "@foo bar", "@b-a-r"],
    "prefix before substring before fuzzy"
  );

  // --- description matching ----------------------------------------------
  var byDesc = chatMentionRankItems({
    skills: [{ name: "ship", description: "deploy pipeline" }]
  }, "deploy", 12);
  assertEq(byDesc.length, 1, "description matches include the skill");
  assertEq(byDesc[0].label, "@ship", "description-matched skill label");

  // --- non-matching skills/agents filtered; file results kept ------------
  var filtered = chatMentionRankItems({
    skills: [
      { name: "review", description: "" },
      { name: "deploy", description: "" }
    ],
    agents: [{ name: "build", description: "" }],
    files: [{ name: "src/lib.rs", description: "" }]
  }, "rev", 12);
  assertEq(
    filtered.map(function (i) { return i.label; }),
    ["@review", "@src/lib.rs"],
    "non-matching skill/agent filtered, /api/fs/find file results kept"
  );

  // --- limit --------------------------------------------------------------
  var limited = chatMentionRankItems({
    skills: [{ name: "a" }, { name: "b" }, { name: "c" }, { name: "d" }]
  }, "", 3);
  assertEq(limited.length, 3, "limit caps the suggestion list");

  // --- hostile names/descriptions carried as data -------------------------
  var xss = chatMentionRankItems({
    skills: [{ name: "<img src=x onerror=alert(1)>", description: "<script>alert(2)</script>" }]
  }, "", 12);
  assertEq(xss[0].label, "@<img src=x onerror=alert(1)>", "hostile names carried as data");
  assertEq(xss[0].description, "<script>alert(2)</script>", "hostile descriptions carried as data");

  console.log("MENTION_PURE_OK");
})();
"#;

#[test]
fn mention_ranking_pure_harness() {
    let source = app_js_source();
    let block = extract_block(&source, MENTION_PURE_BEGIN, MENTION_PURE_END)
        .unwrap_or_else(|| {
            panic!(
                "static/app.js is missing the {} … {} block holding the mention ranking helpers and the menu item builder",
                MENTION_PURE_BEGIN, MENTION_PURE_END
            )
        });
    let script = format!("{block}\n{MENTION_PURE_HARNESS}");
    if run_js_script("chat-mention-pure", &script, "MENTION_PURE_OK").is_none() {
        eprintln!("skipping mention ranking harness: neither node nor gjs found");
    }
}

const STUB_DOM_JS: &str = r#"
function StubEl(tag) {
  this.tagName = tag;
  this.children = [];
  this.className = "";
  this.id = "";
  this.type = "";
  this._text = "";
  this._html = "";
  this.attrs = {};
  this.listeners = {};
}
StubEl.prototype.appendChild = function (child) {
  child.parentNode = this;
  this.children.push(child);
  return child;
};
StubEl.prototype.setAttribute = function (name, value) {
  this.attrs[name] = String(value);
};
StubEl.prototype.getAttribute = function (name) {
  return Object.prototype.hasOwnProperty.call(this.attrs, name) ? this.attrs[name] : null;
};
StubEl.prototype.addEventListener = function (type, fn) {
  if (!this.listeners[type]) this.listeners[type] = [];
  this.listeners[type].push(fn);
};
Object.defineProperty(StubEl.prototype, "textContent", {
  get: function () {
    var t = this._text;
    for (var i = 0; i < this.children.length; i++) t += this.children[i].textContent;
    return t;
  },
  set: function (v) {
    this._text = v == null ? "" : String(v);
    this.children = [];
    this._html = "";
  }
});
Object.defineProperty(StubEl.prototype, "innerHTML", {
  get: function () { return this._html; },
  set: function (v) { this._html = v == null ? "" : String(v); }
});
var document = {
  createElement: function (tag) { return new StubEl(tag); }
};
"#;

const MENTION_DOM_HARNESS: &str = r#"
(function () {
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }
  function findByClass(el, cls, out) {
    out = out || [];
    if (String(el.className || "").split(/\s+/).indexOf(cls) !== -1) out.push(el);
    for (var i = 0; i < el.children.length; i++) findByClass(el.children[i], cls, out);
    return out;
  }
  function allHtml(el) {
    var h = el._html || "";
    for (var i = 0; i < el.children.length; i++) h += allHtml(el.children[i]);
    return h;
  }

  assertTrue(typeof chatComposerMenuItemElement === "function", "chatComposerMenuItemElement defined");

  // --- mention item: label + description + right-aligned type tag --------
  var item = {
    label: "@review",
    value: "@review ",
    description: "Review <b>changes</b>",
    kind: "skill",
    typeLabel: "skill"
  };
  var btn = chatComposerMenuItemElement(item, "menu-option-0", true);
  assertEq(btn.tagName, "button", "option is a button");
  assertEq(btn.type, "button", "button type set");
  assertEq(btn.id, "menu-option-0", "option id passed through");
  assertEq(btn.getAttribute("role"), "option", "listbox option role kept");
  assertEq(btn.getAttribute("aria-selected"), "true", "active option aria-selected");
  assertTrue(
    String(btn.className).indexOf("chat-composer-menu-item") !== -1,
    "menu item class kept"
  );
  assertTrue(String(btn.className).indexOf("is-active") !== -1, "active class kept");
  var labels = findByClass(btn, "chat-composer-menu-label");
  assertEq(labels.length, 1, "one label span");
  assertEq(labels[0].textContent, "@review", "label rendered as text");
  var descs = findByClass(btn, "chat-composer-menu-desc");
  assertEq(descs.length, 1, "one description span");
  assertEq(
    descs[0].textContent,
    "Review <b>changes</b>",
    "description rendered as text, not HTML"
  );
  var kinds = findByClass(btn, "chat-composer-menu-kind");
  assertEq(kinds.length, 1, "one right-aligned type tag");
  assertEq(kinds[0].textContent, "skill", "type tag text");
  assertTrue(allHtml(btn).indexOf("<b>") === -1, "no HTML injection through innerHTML");

  // --- inactive option ----------------------------------------------------
  var inactive = chatComposerMenuItemElement(item, "menu-option-1", false);
  assertEq(inactive.getAttribute("aria-selected"), "false", "inactive aria-selected");
  assertTrue(
    String(inactive.className).indexOf("is-active") === -1,
    "no active class on inactive option"
  );

  // --- agent and file tags (kind fallback when typeLabel is absent) -------
  var agentBtn = chatComposerMenuItemElement(
    { label: "@build", value: "@build ", description: "x", kind: "agent" },
    "m-2",
    false
  );
  assertEq(
    findByClass(agentBtn, "chat-composer-menu-kind")[0].textContent,
    "agent",
    "agent tag"
  );
  var fileBtn = chatComposerMenuItemElement(
    { label: "@src/lib.rs", value: "@src/lib.rs ", description: "x", kind: "file" },
    "m-3",
    false
  );
  assertEq(
    findByClass(fileBtn, "chat-composer-menu-kind")[0].textContent,
    "file",
    "file tag"
  );

  // --- slash items render unchanged and get no mention type tag -----------
  var slash = chatComposerMenuItemElement(
    { label: "/compact", value: "/compact ", description: "Summarize", kind: "slash", name: "compact" },
    "m-4",
    false
  );
  assertEq(
    findByClass(slash, "chat-composer-menu-label")[0].textContent,
    "/compact",
    "slash label still rendered"
  );
  assertEq(
    findByClass(slash, "chat-composer-menu-desc")[0].textContent,
    "Summarize",
    "slash description still rendered"
  );
  assertEq(
    findByClass(slash, "chat-composer-menu-kind").length,
    0,
    "slash items get no type tag"
  );

  // --- hostile label/description stay text --------------------------------
  var hostile = chatComposerMenuItemElement(
    {
      label: "@<img src=x onerror=alert(1)>",
      value: "@x ",
      description: "<script>alert(2)</script>",
      kind: "skill"
    },
    "m-5",
    false
  );
  assertTrue(
    hostile.textContent.indexOf("<img src=x onerror=alert(1)>") !== -1,
    "hostile label present as text"
  );
  assertTrue(
    allHtml(hostile).indexOf("<img") === -1 && allHtml(hostile).indexOf("<script>") === -1,
    "hostile markup never assigned to innerHTML"
  );

  console.log("MENTION_DOM_OK");
})();
"#;

#[test]
fn mention_menu_item_dom_harness() {
    let source = app_js_source();
    let block = extract_block(&source, MENTION_PURE_BEGIN, MENTION_PURE_END)
        .unwrap_or_else(|| {
            panic!(
                "static/app.js is missing the {} … {} block holding the mention ranking helpers and the menu item builder",
                MENTION_PURE_BEGIN, MENTION_PURE_END
            )
        });
    let script = format!("{STUB_DOM_JS}\n{block}\n{MENTION_DOM_HARNESS}");
    if run_js_script("chat-mention-dom", &script, "MENTION_DOM_OK").is_none() {
        eprintln!("skipping mention DOM harness: neither node nor gjs found");
    }
}

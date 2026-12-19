//! RED-phase tests for the shared chat-shell "Open in OpenCode" control.
//!
//! The header of every chat surface (card-session modal, coordinator chat and
//! the standalone subagent session viewer) offers three actions:
//!
//! * Open in Desktop -> `opencode://session/<session-id>`
//! * Copy CLI command -> `opencode --session <session-id> [directory]`
//! * Copy session ID -> the bare id, for the Desktop command palette / TUI
//!
//! The link and command builders are DOM-free and live between marker
//! comments in `static/app.js`, so this file extracts and executes them with
//! `node` (or `gjs`) exactly like `tests/stream_logic.rs`. The markup contract
//! is pinned through the embedded static assets.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

const BEGIN_MARKER: &str = "// BEGIN open-in-opencode-pure";
const END_MARKER: &str = "// END open-in-opencode-pure";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-open-in-opencode-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_ok_text(app: Router, uri: &str) -> String {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    assert_eq!(response.status(), StatusCode::OK, "GET {uri} should be 200");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    String::from_utf8_lossy(&bytes).into_owned()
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

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn extract_pure_block(source: &str) -> String {
    let begin = source.find(BEGIN_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing `{BEGIN_MARKER}`: the DOM-free Open-in-OpenCode \
             builders must be delimited by `{BEGIN_MARKER}` and `{END_MARKER}`"
        )
    });
    let body_start = begin + BEGIN_MARKER.len();
    let end = source[body_start..]
        .find(END_MARKER)
        .unwrap_or_else(|| panic!("static/app.js has `{BEGIN_MARKER}` but no `{END_MARKER}`"));
    source[body_start..body_start + end].to_string()
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_open_in_opencode_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

#[test]
fn open_in_opencode_builders_contract() {
    let path = app_js_path();
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let block = extract_pure_block(&source);
    let harness = format!("{block}\n{HARNESS_JS}\n");
    let harness_path = unique_harness_path();
    std::fs::write(&harness_path, &harness)
        .unwrap_or_else(|e| panic!("failed to write harness {}: {e}", harness_path.display()));

    let output = match Command::new("node").arg(&harness_path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&harness_path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping open_in_opencode_builders_contract: neither `node` nor \
                     `gjs` found in PATH"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs`: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node`: {e}"),
    };

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() || !stdout.contains("OPEN_IN_OPENCODE_OK") {
        panic!(
            "Open-in-OpenCode harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }
    let _ = std::fs::remove_file(&harness_path);
}

#[tokio::test]
async fn shared_chat_shell_headers_offer_open_in_opencode_actions() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    assert_contains_all(
        &body,
        "GET / (index.html)",
        &[
            "Open in OpenCode",
            "Open in Desktop",
            "Copy CLI command",
            "Copy session ID",
            "session not found",
            r#"data-open-in-opencode"#,
            r#"data-open-in-opencode-action="desktop""#,
            r#"data-open-in-opencode-action="cli""#,
            r#"data-open-in-opencode-action="session-id""#,
            r#"data-open-in-opencode-status"#,
            r#"data-surface="coordinator""#,
            r#"data-surface="session""#,
        ],
    );
    // The template plus the two live headers: card session / subagent viewer
    // and coordinator chat.
    assert!(
        body.matches("data-open-in-opencode").count() >= 3,
        "index.html should render the control in the shared template and both live headers"
    );
    assert!(
        body.matches("data-open-in-opencode-status").count() >= 3,
        "every Open in OpenCode menu should include a visible status/feedback line"
    );
}

#[tokio::test]
async fn app_js_wires_session_ids_directories_and_clipboard() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "setupOpenInOpenCodeMenus",
            "openInOpenCodeDeepLink",
            "openInOpenCodeCliCommand",
            "openInOpenCodeSessionId",
            "openInOpenCodeDirectory",
            "openInOpenCodeDesktopLaunch",
            "openInOpenCodeDesktopStatus",
            "data-open-in-opencode-status",
            "opencode://session/",
            "opencode --session",
            "coordinatorUpstreamSessionId",
            "currentSessionViewId",
            "worktree_dir",
            "projectDirectoryById",
            "copyChatText",
            "openInOpenCodeDesktopLaunch(sessionId)",
            "watchOpenInOpenCodeDesktopLaunch(menu, sessionId)",
        ],
    );
    assert!(
        !body.contains("window.location.href = openInOpenCodeDeepLink(sessionId)"),
        "Open in Desktop must not silently assign the custom scheme to window.location"
    );
}

/// Regression (board/f396b0a1): "Copy CLI command" copied only the bare
/// session id. The click wiring read the action via
/// `btn.dataset.openInOpenCodeAction`, but the DOM dataset key derived from
/// `data-open-in-opencode-action` is `openInOpencodeAction` (the attribute
/// segment is all-lowercase "opencode", so only its first letter is
/// capitalised). The mis-read therefore always yielded "", every action fell
/// through to the session-id branch in `handleOpenInOpenCodeAction`, and the
/// full CLI command was never built. Pin the wiring itself — not just the
/// pure builders — so the action must be read from the attribute that the
/// markup actually carries.
#[test]
fn open_in_opencode_cli_wiring_reads_action_attribute() {
    let path = app_js_path();
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));

    assert!(
        source.contains(r#"getAttribute("data-open-in-opencode-action")"#),
        "the menu click handler must read the action from the \
         `data-open-in-opencode-action` attribute the markup carries"
    );
    assert!(
        !source.contains("dataset.openInOpenCodeAction"),
        "the menu click handler must not read `dataset.openInOpenCodeAction`: \
         that key never exists for `data-open-in-opencode-action` (the derived \
         dataset key is `openInOpencodeAction`), so the action was always \"\" \
         and Copy CLI command fell through to copying the bare session id"
    );

    // The cli branch must feed the built command (with directory) to the
    // clipboard helper, and the confirmation must reflect the cli action.
    let begin = source
        .find("async function handleOpenInOpenCodeAction")
        .expect("app.js should define handleOpenInOpenCodeAction");
    let wiring = &source[begin..];
    let wiring_end = wiring
        .find("function setupOpenInOpenCodeMenus")
        .expect("app.js should define setupOpenInOpenCodeMenus after the handler");
    let wiring = &wiring[..wiring_end];
    assert_contains_all(
        wiring,
        "handleOpenInOpenCodeAction",
        &[
            r#"action === "cli""#,
            "openInOpenCodeCliCommand(sessionId, openInOpenCodeDirectory(surface))",
            "await copyChatText(text)",
            "Copied OpenCode CLI command.",
        ],
    );
}

#[tokio::test]
async fn style_css_styles_the_open_in_opencode_menu() {
    let app = test_app().await;
    let body = get_ok_text(app, "/style.css").await;
    assert_contains_all(
        &body,
        "GET /style.css",
        &[
            ".chat-shell-open-menu",
            ".chat-shell-open-menu-panel",
            ".chat-shell-open-menu-item",
            ".chat-shell-open-menu-hint",
            ".chat-shell-open-menu-status",
        ],
    );
}

/// Assertions appended to the extracted pure block; DOM-free so both node
/// and gjs can run them.
const HARNESS_JS: &str = r#"
(function () {
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }

  // Desktop deep link: scheme + session path, URL-encoded.
  assertEq(openInOpenCodeDeepLink("ses_abc"), "opencode://session/ses_abc", "plain deep link");
  assertEq(openInOpenCodeDeepLink("ses abc/1"), "opencode://session/ses%20abc%2F1", "encoded deep link");
  assertEq(openInOpenCodeDeepLink("  ses_abc  "), "opencode://session/ses_abc", "deep link trims");
  assertEq(openInOpenCodeDeepLink(""), "", "empty deep link");

  // CLI command: optional directory, shell-quoted only when needed.
  assertEq(openInOpenCodeCliCommand("ses_abc", ""), "opencode --session ses_abc", "cli without directory");
  assertEq(openInOpenCodeCliCommand("ses_abc", "/home/u/project"), "opencode --session ses_abc /home/u/project", "cli with safe directory");
  assertEq(openInOpenCodeCliCommand("ses_abc", "/home/u/My Project"), "opencode --session ses_abc '/home/u/My Project'", "cli quotes spaced directory");
  assertEq(openInOpenCodeCliCommand("ses_abc", "/home/u/it's here"), "opencode --session ses_abc '/home/u/it'\\''s here'", "cli escapes single quotes");
  assertEq(openInOpenCodeCliCommand("", "/home/u/project"), "", "cli needs a session id");
  assertEq(openInOpenCodeCliCommand("ses_abc", "  "), "opencode --session ses_abc", "blank directory is omitted");

  // Desktop launch: activate a temporary anchor (a user gesture) instead of
  // assigning window.location to the custom scheme, and report failures.
  var clicked = [];
  var fakeAnchor = {
    href: "",
    attrs: {},
    style: {},
    parentNode: null,
    setAttribute: function (name, value) { this.attrs[name] = value; },
    click: function () { clicked.push(this.href); },
    remove: function () { this.parentNode = null; }
  };
  var fakeBody = {
    children: [],
    appendChild: function (el) { el.parentNode = this; this.children.push(el); },
    removeChild: function (el) { el.parentNode = null; this.children = this.children.filter(function (c) { return c !== el; }); }
  };
  var fakeDoc = {
    body: fakeBody,
    createElement: function (tag) {
      if (tag !== "a") throw new Error("expected an anchor, got " + tag);
      return fakeAnchor;
    }
  };
  var launch = openInOpenCodeDesktopLaunch("ses_abc", { document: fakeDoc, window: null });
  assertEq(launch.ok, true, "desktop launch succeeds via anchor");
  assertEq(launch.via, "anchor", "desktop launch uses anchor activation");
  assertEq(clicked, ["opencode://session/ses_abc"], "anchor click carries the deep link");
  assertEq(fakeAnchor.href, "opencode://session/ses_abc", "anchor href is the deep link");
  assertEq(fakeAnchor.attrs.href, "opencode://session/ses_abc", "anchor href set as an attribute");
  assertEq(fakeBody.children.length, 0, "temporary anchor is removed");

  var missing = openInOpenCodeDesktopLaunch("", { document: fakeDoc, window: null });
  assertEq(missing.ok, false, "no session id cannot launch");

  var opened = [];
  var fallback = openInOpenCodeDesktopLaunch("ses abc/1", {
    document: {
      body: fakeBody,
      createElement: function () {
        return {
          style: {},
          setAttribute: function () {},
          click: function () { throw new Error("blocked"); },
          remove: function () { this.parentNode = null; }
        };
      }
    },
    window: { open: function (href, target) { opened.push([href, target]); } }
  });
  assertEq(fallback.ok, true, "blocked anchor falls back to window.open");
  assertEq(fallback.via, "window.open", "fallback reports window.open");
  assertEq(opened, [["opencode://session/ses%20abc%2F1", "_self"]], "window.open carries the deep link");

  var none = openInOpenCodeDesktopLaunch("ses_abc", { document: null, window: null });
  assertEq(none.ok, false, "no launcher reports failure");

  assertEq(openInOpenCodeDesktopStatus("", "missing"), "No OpenCode session id yet for this chat.", "missing session status");
  assertEq(openInOpenCodeDesktopStatus("ses_abc", "opening"), "Opening OpenCode Desktop…", "opening status");
  assertEq(openInOpenCodeDesktopStatus("ses_abc", "opened"), "Opened in OpenCode Desktop.", "opened status");
  var failedStatus = openInOpenCodeDesktopStatus("ses_abc", "failed");
  if (failedStatus.indexOf("No response from OpenCode Desktop") === -1) {
    throw new Error("failed desktop status should explain that Desktop did not respond: " + failedStatus);
  }
  if (failedStatus.indexOf("Copy CLI command") === -1) {
    throw new Error("failed desktop status should point to Copy CLI command: " + failedStatus);
  }

  if (typeof print === "function") {
    print("OPEN_IN_OPENCODE_OK");
  } else {
    console.log("OPEN_IN_OPENCODE_OK");
  }
})();
"#;

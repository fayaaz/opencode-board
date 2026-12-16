//! RED-phase tests for the human-input notifications dropdown.
//!
//! Pins the frontend contract for a notification bell next to the username
//! in `#app-header` that opens a dropdown listing everything needing human
//! input: pending permissions, agent questions and cards waiting for
//! human review, with a pending count and direct navigation.
//!
//! Harness: in-process Axum app via `Config::for_test(temp_sqlite)` +
//! `build_app`, driven with `tower::ServiceExt::oneshot` to GET the embedded
//! static assets (`/`, `/app.js`, `/style.css`) unauthenticated — the same
//! pattern as `tests/card_links_ui.rs`, `tests/card_drawer_modal.rs`,
//! `tests/comments_ui.rs` and `tests/landing_ui.rs`.
//!
//! Contract under test (one test collects EVERY missing piece so the RED
//! failure lists them all):
//!
//! - HTML (`/`): inside `#app-header`, BEFORE `#current-user`, a wrapper
//!   `id="notifications"` containing a
//!   `button#notifications-btn[type=button]` with `aria-label="Notifications"`,
//!   `aria-haspopup="true"`, `aria-expanded="false"`,
//!   `aria-controls="notifications-dropdown"` and a bell SVG/icon; an
//!   initially-`hidden` count badge `#notifications-count-badge`; and a
//!   `div#notifications-dropdown` initially `hidden`, with `role="region"`
//!   and an accessible label, containing `#notifications-list` and an
//!   initially-`hidden` `#notifications-empty`. Existing header/inbox ids
//!   must remain.
//! - CSS (`/style.css`): rules for `.notifications` (position relative),
//!   `.notifications-btn`, `.notifications-count-badge`,
//!   `.notifications-dropdown` (position absolute), `.notifications-list`,
//!   `.notification-item`, `.notification-type`, `.notification-summary`,
//!   `.notification-context`.
//! - JS pure block (`static/app.js`), delimited exactly
//!   `// BEGIN notifications-pure` … `// END notifications-pure`, executable
//!   standalone under `node`/`gjs` (like `tests/quick_view_pure.rs`):
//!   `reviewCardsFromBoard(board)` filters review-list cards and is tolerant
//!   of null/malformed boards; `buildNotifications(input)` returns an
//!   ordered (permissions, questions, review cards) array of items with
//!   `id` (unique/stable), `type`, `typeLabel`, `summary`, `projectId`,
//!   `projectName`, `cardId`, `cardTitle`, `ticketKey`, `sessionId`,
//!   `requestId`, `context`, mapping permission/question to a board card via
//!   session-id aliases with card/project-name fallbacks.
//! - JS wiring: `loadPermissions`/`loadQuestions` store the latest lists and
//!   call `renderNotifications()`; `loadBoard`/`loadAllProjectsBoard` call it
//!   too; `handleBoardChanged` still reloads board + permissions + questions;
//!   `renderNotifications` builds `.notification-item` buttons with
//!   `textContent`, maintains the count badge and empty state;
//!   `toggleNotifications`/`closeNotifications`/a selection handler exist and
//!   manage `hidden`/`aria-expanded` and focus; `wireEvents` binds the button,
//!   document outside-click and Escape; `renderPermission`/`renderQuestion`
//!   expose `data-session-id`/`data-request-id`.
//!
//! A `cargo test --test js_syntax` pass is additionally required after the
//! eventual `app.js` edit (that file guards parseability separately).

use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

const BEGIN_MARKER: &str = "// BEGIN notifications-pure";
const END_MARKER: &str = "// END notifications-pure";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-notifications-ui-{}.sqlite",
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
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET {uri} should be 200 unauthenticated"
    );
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn missing_needles<'a>(body: &str, needles: &[&'a str]) -> Vec<&'a str> {
    needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect()
}

/// The opening `<…>` tag that contains `id="<id>"`, if present.
fn find_tag_containing_id(body: &str, id: &str) -> Option<String> {
    let needle = format!("id=\"{id}\"");
    let pos = body.find(&needle)?;
    let start = body[..pos].rfind('<')?;
    let end_rel = body[pos..].find('>')?;
    Some(body[start..pos + end_rel + 1].to_string())
}

/// Extract a named `function <name>(` body up to the next top-level
/// function / section boundary (pattern from `tests/card_drawer_modal.rs`).
fn extract_function_body_opt(source: &str, name: &str) -> Option<String> {
    let needle = format!("function {name}(");
    let start = source.find(&needle)?;
    let search_from = start + needle.len();
    let mut end = source.len();
    for boundary in ["\nfunction ", "\nasync function ", "\n// ---"] {
        if let Some(rel) = source[search_from..].find(boundary) {
            end = end.min(search_from + rel + 1);
        }
    }
    Some(source[start..end].to_string())
}

/// First present body among several candidate function names.
fn extract_first_function_body_opt(source: &str, names: &[&str]) -> Option<(String, String)> {
    for name in names {
        if let Some(body) = extract_function_body_opt(source, name) {
            return Some(((*name).to_string(), body));
        }
    }
    None
}

/// Declaration of the first rule whose selector list contains exactly
/// `selector` (pattern from `tests/card_links_ui.rs`), or None.
fn css_rule_exact_opt<'a>(css: &'a str, selector: &str) -> Option<&'a str> {
    let mut search_from = 0;
    while let Some(rel) = css[search_from..].find(selector) {
        let start = search_from + rel;
        let at_rule_start = start == 0
            || css.as_bytes()[start - 1].is_ascii_whitespace()
            || css.as_bytes()[start - 1] == b'}'
            || css.as_bytes()[start - 1] == b',';
        if at_rule_start {
            if let Some(open_rel) = css[start..].find('{') {
                let open = start + open_rel;
                if css[start..open]
                    .split(',')
                    .any(|part| part.trim() == selector)
                {
                    let close_rel = css[open..].find('}')?;
                    return Some(&css[open + 1..open + close_rel]);
                }
            }
        }
        search_from = start + selector.len();
    }
    None
}

fn extract_notifications_block_opt(source: &str) -> Option<String> {
    let begin = source.find(BEGIN_MARKER)?;
    let body_start = begin + BEGIN_MARKER.len();
    let rel = source[body_start..].find(END_MARKER)?;
    Some(source[body_start..body_start + rel].to_string())
}

/// True when `js` caches a list of the given kind under any common name
/// (e.g. `latestPermissions`, `pendingQuestions`, …).
fn has_cached_list(js: &str, kind: &str) -> bool {
    let prefixes = [
        "latest",
        "current",
        "pending",
        "all",
        "last",
        "notification",
        "cached",
    ];
    let suffixes = [kind.to_string(), format!("{kind}List")];
    for prefix in prefixes {
        for suffix in &suffixes {
            let id = format!("{prefix}{suffix}");
            for needle in [
                format!("{id} ="),
                format!("let {id}"),
                format!("var {id}"),
                format!("const {id}"),
            ] {
                if js.contains(&needle) {
                    return true;
                }
            }
        }
    }
    false
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_notifications_ui_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

/// Run the extracted notifications-pure block with `node` (falling back to
/// `gjs`). Returns `Some(failure)` on a harness/assertion failure, `None` on
/// success or when neither runtime exists (repo convention).
fn run_notifications_harness(block: &str) -> Option<String> {
    let harness = format!("{HARNESS_PREAMBLE}\n{block}\n{HARNESS_JS}\n");
    let harness_path = unique_harness_path();
    if let Err(e) = std::fs::write(&harness_path, &harness) {
        return Some(format!(
            "failed to write notifications harness {}: {e}",
            harness_path.display()
        ));
    }
    let run = |program: &str| Command::new(program).arg(&harness_path).output();
    let output = match run("node") {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => match run("gjs") {
            Ok(output) => output,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!(
                    "skipping notifications JS harness: neither `node` nor `gjs` found in PATH"
                );
                let _ = std::fs::remove_file(&harness_path);
                return None;
            }
            Err(e) => {
                return Some(format!(
                    "failed to spawn `gjs` for the notifications harness: {e}"
                ));
            }
        },
        Err(e) => {
            return Some(format!(
                "failed to spawn `node` for the notifications harness: {e}"
            ));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() || !stdout.contains("NOTIFICATIONS_UI_OK") {
        return Some(format!(
            "notifications JS harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        ));
    }
    let _ = std::fs::remove_file(&harness_path);
    None
}

#[tokio::test]
async fn notifications_dropdown_ui_contract() {
    let mut failures: Vec<String> = Vec::new();
    let app = test_app().await;

    // ------------------------------------------------------------------
    // 1. HTML: bell + dropdown in the header, inboxes preserved.
    // ------------------------------------------------------------------
    let html = get_ok_text(app.clone(), "/").await;
    let new_ids = [
        "notifications",
        "notifications-btn",
        "notifications-count-badge",
        "notifications-dropdown",
        "notifications-list",
        "notifications-empty",
    ];
    for id in new_ids {
        let needle = format!("id=\"{id}\"");
        let count = html.matches(&needle).count();
        if count != 1 {
            failures.push(format!(
                "index.html should contain exactly one {needle} for the notifications dropdown, found {count}"
            ));
        }
    }
    for id in [
        "current-user",
        "logout-btn",
        "permissions-inbox",
        "permissions-count-badge",
        "permissions-list",
        "questions-inbox",
        "questions-count-badge",
        "questions-list",
    ] {
        let needle = format!("id=\"{id}\"");
        if !html.contains(&needle) {
            failures.push(format!(
                "index.html should preserve the existing {needle} (no inbox/header ids removed)"
            ));
        }
    }

    // Wrapper lives in the header and immediately before the username.
    let header_window = match (html.find("id=\"app-header\""), html.find("</header>")) {
        (Some(start), Some(end)) if end > start => Some((start, end)),
        _ => None,
    };
    let (notif_pos, user_pos) = (
        html.find("id=\"notifications\""),
        html.find("id=\"current-user\""),
    );
    match (header_window, notif_pos, user_pos) {
        (Some((hs, he)), Some(np), Some(up)) => {
            if !(np > hs && np < he) {
                failures.push(
                    "index.html: #notifications wrapper should be inside #app-header".to_string(),
                );
            }
            if np >= up {
                failures.push(
                    "index.html: #notifications wrapper should sit before #current-user in #app-header".to_string(),
                );
            }
        }
        _ => failures.push(
            "index.html: cannot locate #app-header / #notifications / #current-user ordering"
                .to_string(),
        ),
    }

    // Button attributes + bell icon.
    match find_tag_containing_id(&html, "notifications-btn") {
        Some(tag) => {
            for attr in [
                r#"type="button""#,
                r#"aria-label="Notifications"#,
                r#"aria-haspopup="true""#,
                r#"aria-expanded="false""#,
                r#"aria-controls="notifications-dropdown""#,
            ] {
                if !tag.contains(attr) {
                    failures.push(format!(
                        "#notifications-btn should have {attr}; tag was {tag:?}"
                    ));
                }
            }
            let tag_lower = tag.to_lowercase();
            if !tag_lower.contains("<svg") && !tag_lower.contains("bell") {
                failures.push(format!(
                    "#notifications-btn should contain a bell SVG/icon; tag was {tag:?}"
                ));
            }
        }
        None => failures.push("#notifications-btn tag missing (see id count above)".to_string()),
    }
    // Badge + dropdown + empty state start hidden, with accessible label.
    match find_tag_containing_id(&html, "notifications-count-badge") {
        Some(tag) => {
            if !tag.contains("hidden") {
                failures.push(format!(
                    "#notifications-count-badge should start hidden; tag was {tag:?}"
                ));
            }
        }
        None => failures.push("#notifications-count-badge tag missing".to_string()),
    }
    match find_tag_containing_id(&html, "notifications-dropdown") {
        Some(tag) => {
            if !tag.contains("hidden") {
                failures.push(format!(
                    "#notifications-dropdown should start hidden; tag was {tag:?}"
                ));
            }
            if !tag.contains(r#"role="region""#) {
                failures.push(format!(
                    "#notifications-dropdown should have role=\"region\"; tag was {tag:?}"
                ));
            }
            let labelled =
                tag.contains(r#"aria-label="Notifications"#) || tag.contains("aria-labelledby=");
            if !labelled {
                failures.push(format!(
                    "#notifications-dropdown should have an accessible label (aria-label/aria-labelledby); tag was {tag:?}"
                ));
            }
        }
        None => failures.push("#notifications-dropdown tag missing".to_string()),
    }
    match find_tag_containing_id(&html, "notifications-empty") {
        Some(tag) => {
            if !tag.contains("hidden") {
                failures.push(format!(
                    "#notifications-empty should start hidden; tag was {tag:?}"
                ));
            }
        }
        None => failures.push("#notifications-empty tag missing".to_string()),
    }

    // ------------------------------------------------------------------
    // 2. CSS: dropdown + notification item rules.
    // ------------------------------------------------------------------
    let css = get_ok_text(app.clone(), "/style.css").await;
    for selector in [
        ".notifications",
        ".notifications-btn",
        ".notifications-count-badge",
        ".notifications-dropdown",
        ".notifications-list",
        ".notification-item",
        ".notification-type",
        ".notification-summary",
        ".notification-context",
    ] {
        if css_rule_exact_opt(&css, selector).is_none() {
            failures.push(format!(
                "style.css should contain a CSS rule for selector {selector}"
            ));
        }
    }
    if let Some(body) = css_rule_exact_opt(&css, ".notifications") {
        if !(body.contains("position") && body.contains("relative")) {
            failures.push(
                "style.css .notifications rule should set position: relative (dropdown anchor)"
                    .to_string(),
            );
        }
    }
    if let Some(body) = css_rule_exact_opt(&css, ".notifications-dropdown") {
        if !(body.contains("position") && body.contains("absolute")) {
            failures.push(
                "style.css .notifications-dropdown rule should set position: absolute".to_string(),
            );
        }
    }

    // ------------------------------------------------------------------
    // 3. JS static wiring: helpers, block markers, render/refresh, events.
    // ------------------------------------------------------------------
    let js = get_ok_text(app, "/app.js").await;
    let global_needles = [
        BEGIN_MARKER,
        END_MARKER,
        "function reviewCardsFromBoard(",
        "function buildNotifications(",
        "function renderNotifications(",
        "function toggleNotifications(",
        "function closeNotifications(",
    ];
    let missing = missing_needles(&js, &global_needles);
    if !missing.is_empty() {
        failures.push(format!(
            "app.js should define the notifications helpers {global_needles:?}; missing: {missing:?}"
        ));
    }
    if extract_first_function_body_opt(
        &js,
        &[
            "selectNotification",
            "openNotification",
            "navigateToNotification",
            "handleNotificationSelect",
            "handleNotificationClick",
        ],
    )
    .is_none()
    {
        failures.push(
            "app.js should define a notification selection/navigation handler (selectNotification/openNotification/navigateToNotification/…)"
                .to_string(),
        );
    }

    // Latest lists are cached + every permission/question path refreshes.
    for (fn_name, kind) in [
        ("loadPermissions", "Permissions"),
        ("loadQuestions", "Questions"),
    ] {
        match extract_function_body_opt(&js, fn_name) {
            Some(body) => {
                if !body.contains("renderNotifications()") {
                    failures.push(format!(
                        "{fn_name}() should call renderNotifications() so the dropdown tracks its list (success/empty/error)"
                    ));
                }
            }
            None => failures.push(format!("app.js should define {fn_name}")),
        }
        if !has_cached_list(&js, kind) {
            failures.push(format!(
                "app.js should cache the latest {kind} list (e.g. latest{kind}) for the dropdown"
            ));
        }
    }

    // Board loads refresh the review portion of the dropdown too.
    for fn_name in ["loadBoard", "loadAllProjectsBoard"] {
        match extract_function_body_opt(&js, fn_name) {
            Some(body) => {
                if !body.contains("renderNotifications()") {
                    failures.push(format!(
                        "{fn_name}() should call renderNotifications() after updating currentBoard"
                    ));
                }
            }
            None => failures.push(format!("app.js should define {fn_name}")),
        }
    }
    // Preserve the existing live-update flow.
    match extract_function_body_opt(&js, "handleBoardChanged") {
        Some(body) => {
            for call in ["loadBoard(", "loadPermissions()", "loadQuestions()"] {
                if !body.contains(call) {
                    failures.push(format!(
                        "handleBoardChanged should still call {call} for live WS/refetch updates"
                    ));
                }
            }
        }
        None => failures.push("app.js should define handleBoardChanged".to_string()),
    }

    // renderNotifications: safe DOM, count badge and empty-state updates.
    match extract_function_body_opt(&js, "renderNotifications") {
        Some(body) => {
            for needle in [
                "buildNotifications(",
                "notification-item",
                "createElement(",
                "textContent",
                "notifications-count-badge",
                "notifications-empty",
                "hidden",
            ] {
                if !body.contains(needle) {
                    failures.push(format!(
                        "renderNotifications should use {needle:?} (build items via buildNotifications, create .notification-item buttons with textContent, update the count badge and empty state); missing in its body"
                    ));
                }
            }
        }
        None => failures
            .push("app.js should define renderNotifications (see global needles)".to_string()),
    }

    // Toggle/close manage hidden + aria-expanded; close returns focus.
    match extract_function_body_opt(&js, "toggleNotifications") {
        Some(body) => {
            for needle in ["hidden", "aria-expanded", "notifications-dropdown"] {
                if !body.contains(needle) {
                    failures.push(format!(
                        "toggleNotifications should toggle hidden and aria-expanded on #notifications-dropdown; missing {needle:?}"
                    ));
                }
            }
        }
        None => failures.push("app.js should define toggleNotifications".to_string()),
    }
    match extract_function_body_opt(&js, "closeNotifications") {
        Some(body) => {
            for needle in ["hidden", "aria-expanded", "notifications-btn", "focus("] {
                if !body.contains(needle) {
                    failures.push(format!(
                        "closeNotifications should hide the dropdown, reset aria-expanded and return focus to #notifications-btn; missing {needle:?}"
                    ));
                }
            }
        }
        None => failures.push("app.js should define closeNotifications".to_string()),
    }

    // Selection handler navigates by notification type.
    if let Some((name, body)) = extract_first_function_body_opt(
        &js,
        &[
            "selectNotification",
            "openNotification",
            "navigateToNotification",
            "handleNotificationSelect",
            "handleNotificationClick",
        ],
    ) {
        for needle in ["permission", "question", "review"] {
            if !body.to_lowercase().contains(needle) {
                failures.push(format!(
                    "{name} should branch on notification type ({needle}) to navigate"
                ));
            }
        }
        if !(body.contains("openDrawer(")
            || body.contains("scrollIntoView(")
            || body.contains("focus("))
        {
            failures.push(format!(
                "{name} should navigate to the item (openDrawer / scrollIntoView / focus)"
            ));
        }
    }

    // wireEvents: button click, document outside-click, Escape.
    match extract_function_body_opt(&js, "wireEvents") {
        Some(body) => {
            if !(body.contains("notifications-btn") && body.contains("toggleNotifications(")) {
                failures.push(
                    "wireEvents should bind #notifications-btn click to toggleNotifications"
                        .to_string(),
                );
            }
            if !(body.contains("closest(") && body.contains("\"#notifications\"")) {
                failures.push(
                    "wireEvents should bind a document outside-click handler ignoring clicks inside #notifications (closest(\"#notifications\"))"
                        .to_string(),
                );
            }
            if !(body.contains("keydown")
                && body.contains("Escape")
                && body.contains("closeNotifications("))
            {
                failures.push(
                    "wireEvents should close the dropdown on Escape via the document keydown handler"
                        .to_string(),
                );
            }
        }
        None => failures.push("app.js should define wireEvents".to_string()),
    }

    // Sidebar request boxes expose matchable data attributes.
    for (fn_name, session_attr, request_attr) in [
        ("renderPermission", "data-session-id", "data-request-id"),
        ("renderQuestion", "data-session-id", "data-request-id"),
    ] {
        match extract_function_body_opt(&js, fn_name) {
            Some(body) => {
                let has_session = body.contains(session_attr)
                    || body.contains("dataset.sessionId")
                    || body.contains("dataset[\"sessionId\"]");
                let has_request = body.contains(request_attr)
                    || body.contains("dataset.requestId")
                    || body.contains("dataset[\"requestId\"]");
                if !has_session {
                    failures.push(format!(
                        "{fn_name} should expose data-session-id on the rendered request box"
                    ));
                }
                if !has_request {
                    failures.push(format!(
                        "{fn_name} should expose data-request-id on the rendered request box"
                    ));
                }
            }
            None => failures.push(format!("app.js should define {fn_name}")),
        }
    }

    // ------------------------------------------------------------------
    // 4. Behavioural harness over the BEGIN/END notifications-pure block.
    // ------------------------------------------------------------------
    match extract_notifications_block_opt(&js) {
        Some(block) => {
            if let Some(failure) = run_notifications_harness(&block) {
                failures.push(failure);
            }
        }
        None => failures.push(format!(
            "app.js is missing the `{BEGIN_MARKER}` … `{END_MARKER}` block holding reviewCardsFromBoard/buildNotifications (JS harness skipped)"
        )),
    }

    assert!(
        failures.is_empty(),
        "notifications dropdown UI contract failures ({}):\n- {}",
        failures.len(),
        failures.join("\n- ")
    );
}

/// Minimal stubs for the extracted pure block (which should not need them).
const HARNESS_PREAMBLE: &str = r#"
function asArray(value, keys) {
  if (Array.isArray(value)) return value;
  if (value && typeof value === "object") {
    for (var i = 0; i < (keys || []).length; i++) {
      var v = value[keys[i]];
      if (Array.isArray(v)) return v;
    }
  }
  return [];
}
"#;

/// Behavioural assertions appended after the extracted pure block.
const HARNESS_JS: &str = r#"
(function () {
  function assertTrue(v, label) {
    if (!v) throw new Error(label + " expected truthy, got " + JSON.stringify(v));
  }
  function assertEq(a, b, label) {
    var sa = JSON.stringify(a), sb = JSON.stringify(b);
    if (sa !== sb) throw new Error(label + " expected " + sb + " got " + sa);
  }
  function assertContains(h, n, label) {
    var s = String(h == null ? "" : h);
    if (s.indexOf(n) === -1) {
      throw new Error(label + " expected to contain " + JSON.stringify(n) + " in " + s.slice(0, 500));
    }
  }
  function nonEmpty(v) { return typeof v === "string" && v.length > 0; }

  assertTrue(typeof reviewCardsFromBoard === "function", "reviewCardsFromBoard defined");
  assertTrue(typeof buildNotifications === "function", "buildNotifications defined");

  // --- reviewCardsFromBoard: review-list only, tolerant of bad boards ----
  assertEq(reviewCardsFromBoard(null), [], "reviewCardsFromBoard(null)");
  assertEq(reviewCardsFromBoard(undefined), [], "reviewCardsFromBoard(undefined)");
  assertEq(reviewCardsFromBoard({}), [], "reviewCardsFromBoard({})");
  assertEq(reviewCardsFromBoard({ lists: null }), [], "reviewCardsFromBoard lists null");
  assertEq(reviewCardsFromBoard({ lists: "nope" }), [], "reviewCardsFromBoard lists non-array");
  assertEq(reviewCardsFromBoard({ lists: {} }), [], "reviewCardsFromBoard lists object");

  var c3 = { id: "c3", title: "Review A", ticket_key: "PRJ-11", project_id: "p1", list_kind: "review", session_id: "sess-r" };
  var board = {
    lists: [
      { kind: "ready", cards: [{ id: "r1" }] },
      { kind: "review", cards: [c3, { id: "c4", ticket_key: "PRJ-12", project_id: "p1", list_kind: "review" }] },
      { kind: "done", cards: [{ id: "d1" }] }
    ]
  };
  var rev = reviewCardsFromBoard(board);
  assertEq(rev.length, 2, "reviewCardsFromBoard returns review-list cards only");
  assertEq(rev[0].id, "c3", "review card c3 first");
  assertEq(rev[1].id, "c4", "review card c4 second");

  // --- buildNotifications: tolerant of null/non-array inputs ------------
  assertEq(buildNotifications(), [], "buildNotifications() no args");
  assertEq(buildNotifications(null), [], "buildNotifications(null)");
  assertEq(buildNotifications({}), [], "buildNotifications({})");
  assertEq(
    buildNotifications({ permissions: null, questions: "x", reviewCards: 5, allCards: null, projectNames: null }).length,
    0,
    "buildNotifications malformed inputs"
  );

  // --- full fixture: ordering, mapping, fields --------------------------
  var projectNames = { p1: "Project One", p2: "Project Two" };
  var allCards = [
    { id: "c1", title: "Matched Card", ticket_key: "PRJ-9", project_id: "p2", session_id: "sess-match" },
    { id: "c2", title: "Question Card", ticket_key: "PRJ-10", project_id: "p1", sessionId: "sess-q" },
    c3
  ];
  var permissions = [
    { id: "perm-1", sessionID: "sess-match", permission: "Bash", pattern: "git push" },
    { id: "perm-2", sessionID: "sess-unknown", action: "write" }
  ];
  var questions = [
    { id: "q-1", sessionId: "sess-q", question: "Which approach?" },
    {}
  ];
  var reviewCards = [c3, { id: "c4", ticket_key: "PRJ-12", project_id: "p1" }];
  var input = { permissions: permissions, questions: questions, reviewCards: reviewCards, allCards: allCards, projectNames: projectNames };
  var items = buildNotifications(input);
  assertEq(items.length, 6, "buildNotifications returns every item");

  assertEq(items[0].type, "permission", "item0 type permission");
  assertEq(items[1].type, "permission", "item1 type permission");
  assertEq(items[2].type, "question", "item2 type question");
  assertEq(items[3].type, "question", "item3 type question");
  assertEq(items[4].type, "review", "item4 type review");
  assertEq(items[5].type, "review", "item5 type review");

  var labels = { permission: "Permission", question: "Question", review: "Review" };
  var required = ["projectId", "projectName", "cardId", "cardTitle", "ticketKey", "sessionId", "requestId", "context"];
  for (var i = 0; i < items.length; i++) {
    var it = items[i];
    assertEq(it.typeLabel, labels[it.type], "typeLabel for " + it.type);
    assertTrue(nonEmpty(it.id), "item id is a non-empty string at " + i);
    assertTrue(nonEmpty(it.summary), "item summary is a non-empty string at " + i);
    assertTrue(nonEmpty(it.context), "item context is a non-empty string at " + i);
    for (var k = 0; k < required.length; k++) {
      assertTrue(Object.prototype.hasOwnProperty.call(it, required[k]), "item has field " + required[k] + " at " + i);
    }
  }

  // ids are unique and stable across calls
  var ids = items.map(function (it) { return it.id; });
  var seen = {};
  for (var j = 0; j < ids.length; j++) {
    assertTrue(!seen[ids[j]], "notification id is unique: " + ids[j]);
    seen[ids[j]] = true;
  }
  var items2 = buildNotifications(input);
  assertEq(items2.map(function (it) { return it.id; }), ids, "notification ids stable across calls");

  // permission -> card via sessionID alias, project via projectNames
  assertEq(items[0].cardId, "c1", "permission cardId");
  assertEq(items[0].cardTitle, "Matched Card", "permission cardTitle");
  assertEq(items[0].ticketKey, "PRJ-9", "permission ticketKey");
  assertEq(items[0].projectId, "p2", "permission projectId");
  assertEq(items[0].projectName, "Project Two", "permission projectName from projectNames");
  assertEq(items[0].sessionId, "sess-match", "permission sessionId");
  assertEq(items[0].requestId, "perm-1", "permission requestId");
  assertContains(items[0].summary, "Bash", "permission summary uses permission field");

  // question -> card via camelCase sessionId alias
  assertEq(items[2].cardId, "c2", "question cardId via sessionId alias");
  assertContains(items[2].summary, "Which approach?", "question summary uses question field");

  // unmatched permission still carries session/request context
  assertTrue(
    String(items[1].context).indexOf("sess-unknown") !== -1 || String(items[1].context).indexOf("perm-2") !== -1,
    "unmatched permission context includes session/request context"
  );

  // review item fields come from the card
  assertEq(items[4].cardId, "c3", "review cardId from card");
  assertEq(items[4].cardTitle, "Review A", "review cardTitle from card");
  assertEq(items[4].ticketKey, "PRJ-11", "review ticketKey from card");
  assertEq(items[4].projectId, "p1", "review projectId from card");
  assertEq(items[4].projectName, "Project One", "review projectName from projectNames");
  assertContains(items[4].summary, "Review A", "review summary uses card title");

  // fallback summaries
  var fb = buildNotifications({
    permissions: [{}],
    questions: [{}],
    reviewCards: [{ id: "rx", project_id: "pX" }],
    allCards: [],
    projectNames: {}
  });
  assertEq(fb[0].summary, "Permission request", "permission fallback summary");
  assertEq(fb[1].summary, "Agent question", "question fallback summary");
  assertEq(fb[2].summary, "Card waiting for review", "review fallback summary");

  console.log("NOTIFICATIONS_UI_OK");
})();
"#;

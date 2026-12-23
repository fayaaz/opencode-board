//! RED-phase static-contract + JS-harness tests for chat parity
//! accessibility: unique live DOM ids / labelled jump controls, live
//! status roles, tablist/tab/tabpanel semantics for the always-visible
//! top chat frame (no modal background inert), and combobox/listbox
//! semantics for the composer slash/@ menus.
//!
//! These tests follow the in-process Axum harness pattern of
//! `tests/chat_parity_shell.rs`: `Config::for_test(<temp sqlite>)` +
//! `build_app`, driven with `tower::ServiceExt::oneshot`, fetching `/`
//! and `/app.js` unauthenticated. Test 4 additionally executes the
//! marked pure block from `app.js` with `node` (fallback `gjs`), the
//! same extraction pattern as `tests/stream_logic.rs`.
//!
//! Implementer-facing names pinned here:
//! - HTML: one live `id="session-jump-latest"` (wrapper) around one
//!   labelled `id="session-viewer-jump-latest"` button, one labelled
//!   `id="coordinator-chat-jump-latest"` button; `role="status"` +
//!   `aria-live="polite"` on `#session-viewer-status` and
//!   `#live-indicator`; `#session-viewer` is a non-modal `role="region"` /
//!   `role="tabpanel"` inside `#chat-frame`; `#chat-tabs` is a
//!   `role="tablist"` with `aria-selected` / `aria-controls` tabs and
//!   hidden inactive panels.
//! - JS: `renderChatTabs` / `activateChatTab` / `closeChatTab` manage
//!   tab ARIA state; `aria-busy` managed on the session status/streaming path; a
//!   `// BEGIN chat-composer-aria-pure` … `// END chat-composer-aria-pure`
//!   pure block exposing `chatComposerOptionId` and
//!   `chatComposerAriaState`.

use std::collections::BTreeMap;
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

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-parity-audit-{}.sqlite",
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

fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{uri} should contain all of {needles:?}; missing: {missing:?} \
         (body is {} chars)",
        body.chars().count()
    );
}

fn assert_contains_none(body: &str, uri: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| body.contains(needle))
        .collect();
    assert!(
        present.is_empty(),
        "{uri} should NOT contain any of {needles:?}; present: {present:?}"
    );
}

/// Remove every `<template …>…</template>` span. Template content is
/// inert (cloned at runtime with id rewriting by `mountChatShell`), so
/// its ids are not live DOM ids and must not count toward duplicates.
fn strip_template_content(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut rest = html;
    loop {
        let Some(open) = rest.find("<template") else {
            result.push_str(rest);
            break;
        };
        result.push_str(&rest[..open]);
        let after_open = &rest[open..];
        let Some(close_rel) = after_open.find("</template>") else {
            // No closing tag: drop the remainder rather than counting
            // inert template ids as live.
            break;
        };
        rest = &after_open[close_rel + "</template>".len()..];
    }
    result
}

fn collect_ids(body: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = body;
    while let Some(pos) = rest.find("id=\"") {
        let after = &rest[pos + "id=\"".len()..];
        let Some(end) = after.find('"') else { break };
        ids.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    ids
}

/// Return the opening `<…>` tag that contains `id="<id>"`.
fn tag_containing_id(body: &str, id: &str) -> String {
    let needle = format!("id=\"{id}\"");
    let pos = body.find(&needle).unwrap_or_else(|| {
        panic!("index.html should contain {needle} (searched for the tag carrying id \"{id}\")")
    });
    let start = body[..pos]
        .rfind('<')
        .unwrap_or_else(|| panic!("tag carrying {needle} has no opening '<' before it"));
    let end_rel = body[pos..]
        .find('>')
        .unwrap_or_else(|| panic!("tag carrying {needle} has no closing '>' after it"));
    body[start..pos + end_rel + 1].to_string()
}

/// Assert the jump-to-latest control for `id` carries
/// `aria-label="Jump to latest message"`.
///
/// For the button ids the enclosing tag is the button itself. For
/// `session-jump-latest` the live markup keeps that id on a wrapper
/// `<span>` around the `session-viewer-jump-latest` button (app.js
/// toggles the wrapper's `hidden`), so the label may live on the
/// wrapper tag or on the immediately nested button tag. A button tag
/// without the label never passes via a following sibling.
fn assert_jump_control_labelled(body: &str, id: &str) {
    let label = r#"aria-label="Jump to latest message""#;
    let tag = tag_containing_id(body, id);
    if tag.contains(label) {
        return;
    }
    if !tag.starts_with("<button") {
        // Wrapper element: look at the tag immediately inside it.
        let needle = format!("id=\"{id}\"");
        let pos = body
            .find(&needle)
            .expect("tag_containing_id already found it");
        if let Some(gt_rel) = body[pos..].find('>') {
            let after_tag = body[pos + gt_rel + 1..].trim_start();
            if let Some(inner) = after_tag.strip_prefix('<') {
                if !inner.starts_with('/') {
                    if let Some(inner_end) = inner.find('>') {
                        let inner_tag = format!("<{}", &inner[..inner_end + 1]);
                        if inner_tag.contains(label) {
                            return;
                        }
                    }
                }
            }
        }
    }
    panic!("jump control #{id} should carry {label}; enclosing tag was {tag:?}");
}

/// Extract a named `function <name>(` body: from the definition up to
/// the next top-level `\nfunction ` / `\nasync function ` / `\n// ---`
/// boundary, so assertions are scoped to the right function.
fn extract_function_body(source: &str, name: &str) -> String {
    let needle = format!("function {name}(");
    let start = source
        .find(&needle)
        .unwrap_or_else(|| panic!("app.js should define {needle}… (missing function {name})"));
    let search_from = start + needle.len();
    let mut end = source.len();
    for boundary in ["\nfunction ", "\nasync function ", "\n// ---"] {
        if let Some(rel) = source[search_from..].find(boundary) {
            end = end.min(search_from + rel + 1);
        }
    }
    source[start..end].to_string()
}

/// Extract the text between the given pure-block marker comments
/// (same pattern as `tests/stream_logic.rs`).
fn extract_pure_block(source: &str, begin_marker: &str, end_marker: &str) -> String {
    let begin = source.find(begin_marker).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing the `{begin_marker}` marker: the pure \
             chat-composer aria block must exist in app.js, delimited by \
             `{begin_marker}` and `{end_marker}`"
        )
    });
    let body_start = begin + begin_marker.len();
    let end = source[body_start..].find(end_marker).unwrap_or_else(|| {
        panic!(
            "static/app.js has `{begin_marker}` but is missing the closing \
             `{end_marker}` marker"
        )
    });
    source[body_start..body_start + end].to_string()
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_chat_parity_audit_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// ---------------------------------------------------------------------------
// 1. Unique live DOM ids and one labelled jump control per surface
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unique_live_dom_ids_and_one_labelled_jump_control_per_surface() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    // Template content is inert/cloned with id rewriting, so strip it
    // before collecting live DOM ids.
    let live = strip_template_content(&body);

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for id in collect_ids(&live) {
        *counts.entry(id).or_insert(0) += 1;
    }
    let duplicates: Vec<String> = counts
        .iter()
        .filter(|(_, count)| **count > 1)
        .map(|(id, count)| format!("id=\"{id}\" x{count}"))
        .collect();
    assert!(
        duplicates.is_empty(),
        "index.html should have NO duplicate live DOM ids (template \
         content excluded); duplicated ids: {duplicates:?}"
    );

    for id in [
        "session-jump-latest",
        "session-viewer-jump-latest",
        "coordinator-chat-jump-latest",
    ] {
        let count = counts.get(id).copied().unwrap_or(0);
        assert_eq!(
            count, 1,
            "index.html should contain exactly one occurrence of \
             id=\"{id}\" in live DOM (template content excluded), found {count}"
        );
        assert_jump_control_labelled(&live, id);
    }
}

// ---------------------------------------------------------------------------
// 2. Status roles and aria-busy
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_and_live_status_regions_have_status_role_and_aria_busy() {
    let app = test_app().await;
    let body = get_ok_text(app.clone(), "/").await;

    let session_status_tag = tag_containing_id(&body, "session-viewer-status");
    assert!(
        session_status_tag.contains(r#"role="status""#),
        "#session-viewer-status should have role=\"status\"; tag was {session_status_tag:?}"
    );
    assert!(
        session_status_tag.contains(r#"aria-live="polite""#),
        "#session-viewer-status should have aria-live=\"polite\"; \
         tag was {session_status_tag:?}"
    );

    let live_indicator_tag = tag_containing_id(&body, "live-indicator");
    assert!(
        live_indicator_tag.contains(r#"role="status""#),
        "#live-indicator should have role=\"status\"; tag was {live_indicator_tag:?}"
    );
    assert!(
        live_indicator_tag.contains(r#"aria-live="polite""#),
        "#live-indicator should have aria-live=\"polite\"; \
         tag was {live_indicator_tag:?}"
    );

    // The session status/streaming code should manage aria-busy (e.g.
    // set on the status element while a response is streaming).
    let js = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &["aria-busy", "setAttribute(\"aria-busy\""],
    );
}

// ---------------------------------------------------------------------------
// 3. Non-modal tablist/tab/tabpanel semantics (no background inert)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_tablist_and_tabpanel_aria_semantics() {
    let app = test_app().await;
    let js = get_ok_text(app.clone(), "/app.js").await;
    let body = get_ok_text(app, "/").await;

    let tabs_tag = tag_containing_id(&body, "chat-tabs");
    assert!(
        tabs_tag.contains(r#"role="tablist""#),
        "#chat-tabs should carry role=\"tablist\"; tag was {tabs_tag:?}"
    );

    let coordinator_tab = tag_containing_id(&body, "chat-tab-coordinator");
    for needle in [
        r#"data-chat-tab="coordinator""#,
        r#"role="tab""#,
        r#"aria-selected="true""#,
        r#"aria-controls="coordinator-chat-section""#,
    ] {
        assert!(
            coordinator_tab.contains(needle),
            "coordinator tab should carry {needle}; tag was {coordinator_tab:?}"
        );
    }
    assert!(
        !coordinator_tab.contains("chat-tab-close"),
        "coordinator chat tab must not be closable; tag was {coordinator_tab:?}"
    );

    // The session surface is a tab panel/region, not a modal dialog; no
    // backdrop or inert-background handling remains.
    let viewer_tag = tag_containing_id(&body, "session-viewer");
    assert!(
        viewer_tag.contains(r#"role="region""#) || viewer_tag.contains(r#"role="tabpanel""#),
        "#session-viewer should be a non-modal tab panel/region; tag was {viewer_tag:?}"
    );
    assert!(
        !viewer_tag.contains(r#"role="dialog""#) && !viewer_tag.contains(r#"aria-modal="true""#),
        "#session-viewer must not be a modal dialog; tag was {viewer_tag:?}"
    );
    assert!(
        !body.contains(r#"id="session-chat-backdrop""#),
        "index.html should no longer contain the modal backdrop"
    );

    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "renderChatTabs",
            "activateChatTab",
            "closeChatTab",
            "aria-selected",
            "aria-controls",
        ],
    );
    assert_contains_none(
        &js,
        "GET /app.js",
        &["setSessionModalBackgroundInert", "session-chat-backdrop"],
    );

    let tabs_body = extract_function_body(&js, "renderChatTabs");
    assert!(
        tabs_body.contains("aria-selected") || tabs_body.contains("aria-controls"),
        "renderChatTabs should maintain tab ARIA state; body was:\n{tabs_body}"
    );
}

// ---------------------------------------------------------------------------
// 4. Composer slash/@ menu combobox/listbox semantics (+ pure contract)
// ---------------------------------------------------------------------------

const COMPOSER_ARIA_BEGIN: &str = "// BEGIN chat-composer-aria-pure";
const COMPOSER_ARIA_END: &str = "// END chat-composer-aria-pure";

#[tokio::test]
async fn composer_slash_at_menu_combobox_listbox_semantics_and_pure_aria_state() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;

    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            COMPOSER_ARIA_BEGIN,
            COMPOSER_ARIA_END,
            "setAttribute(\"role\", \"listbox\")",
            "aria-selected",
            "aria-activedescendant",
            "aria-controls",
            "aria-expanded",
            "aria-autocomplete",
        ],
    );

    // Execute the marked pure block with harness assertions for the
    // exact chatComposerOptionId / chatComposerAriaState contract.
    let block = extract_pure_block(&js, COMPOSER_ARIA_BEGIN, COMPOSER_ARIA_END);
    let harness = format!("{block}\n{HARNESS_JS}\n");
    let harness_path = unique_harness_path();
    std::fs::write(&harness_path, &harness)
        .unwrap_or_else(|e| panic!("failed to write harness {}: {e}", harness_path.display()));

    // Preferred: `node <file>`, like `tests/js_syntax.rs` /
    // `tests/stream_logic.rs`. Fall back to `gjs <file>`; skip only if
    // neither exists.
    let output = match Command::new("node").arg(&harness_path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&harness_path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping composer_slash_at_menu_combobox_listbox_semantics: \
                         neither `node` nor `gjs` found in PATH, so the \
                         chat-composer aria harness cannot be executed"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => {
                    panic!("failed to spawn `gjs` for the chat-composer aria harness: {e}")
                }
            }
        }
        Err(e) => {
            panic!("failed to spawn `node` for the chat-composer aria harness: {e}")
        }
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("CHAT_PARITY_AUDIT_OK") {
        panic!(
            "chat-composer aria pure harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }

    let _ = std::fs::remove_file(&harness_path);
}

/// Assertions for the pure chat-composer aria contract, appended to the
/// extracted block. Kept DOM-free and compatible with both node and gjs.
const HARNESS_JS: &str = r#"
(function () {
  function assertTrue(value, label) {
    if (!value) {
      throw new Error(label + " expected truthy got " + JSON.stringify(value));
    }
  }

  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) {
      throw new Error(label + " expected " + e + " got " + a);
    }
  }

  function assertAriaState(menuId, itemCount, activeIndex, open, expectedExpanded, expectedDescendant, expectedOptionIds, label) {
    var state = chatComposerAriaState(menuId, itemCount, activeIndex, open);
    assertTrue(state && typeof state === "object", label + " returns an object");
    assertEq(state.expanded, expectedExpanded, label + " expanded");
    assertEq(state.activeDescendant, expectedDescendant, label + " activeDescendant");
    if (expectedOptionIds !== null) {
      assertEq(state.optionIds, expectedOptionIds, label + " optionIds");
    }
  }

  var menuId = "session-chat-composer-menu";

  // -- chatComposerOptionId ----------------------------------------------
  assertEq(chatComposerOptionId(menuId, 0), "session-chat-composer-menu-option-0", "option id for index 0");
  assertEq(chatComposerOptionId(menuId, 3), "session-chat-composer-menu-option-3", "option id for index 3");

  var allThree = [
    "session-chat-composer-menu-option-0",
    "session-chat-composer-menu-option-1",
    "session-chat-composer-menu-option-2"
  ];

  // -- open with items: expanded, active descendant, option ids ----------
  assertAriaState(menuId, 3, 0, true, true, "session-chat-composer-menu-option-0", allThree, "open, first item active");
  assertAriaState(menuId, 3, 1, true, true, "session-chat-composer-menu-option-1", allThree, "open, second item active");

  // -- wrap-around of the active index -----------------------------------
  assertAriaState(menuId, 3, -1, true, true, "session-chat-composer-menu-option-2", allThree, "activeIndex -1 wraps to last option");
  assertAriaState(menuId, 3, 4, true, true, "session-chat-composer-menu-option-1", allThree, "activeIndex 4 wraps to option 1");

  // -- closed: not expanded, no active descendant ------------------------
  assertAriaState(menuId, 3, 0, false, false, "", null, "closed with items");
  assertAriaState(menuId, 3, 2, false, false, "", null, "closed with items, later index");

  // -- no items: not expanded even when open, no option ids --------------
  assertAriaState(menuId, 0, 0, true, false, "", [], "open with zero items");
  assertAriaState(menuId, 0, 0, false, false, "", [], "closed with zero items");

  if (typeof print === "function") {
    print("CHAT_PARITY_AUDIT_OK");
  } else {
    console.log("CHAT_PARITY_AUDIT_OK");
  }
})();
"#;

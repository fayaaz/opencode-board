//! OPENCO-177: single-page chat frame with tabs, OpenCode-terminal look, and
//! agent/subagent indicators folded into ticket cards.
//!
//! This test pins the implementer-facing contract for the new layout:
//!
//! **HTML (`GET /`)** — one page, chat frame at the top of `#board-area`
//! (before `#board-filters` and `#board-columns`):
//! - `<div id="chat-frame" class="chat-frame chat-terminal">` wraps
//!   `#chat-tabs` (`role="tablist"`), `#coordinator-chat-section` and
//!   `#session-viewer`.
//! - `#chat-tabs` contains a non-closable coordinator tab button
//!   `id="chat-tab-coordinator" data-chat-tab="coordinator" role="tab"`
//!   `aria-selected="true"` `aria-controls="coordinator-chat-section"`.
//! - `#session-viewer` is a tab panel/region inside `#chat-frame`
//!   (`role="region"` or `role="tabpanel"`), NOT a modal dialog.
//! - `#session-chat-modal`, `#session-chat-backdrop`,
//!   `class="session-chat-backdrop"` and `#board-now-strip` are absent.
//!
//! **CSS (`GET /style.css`)** — `.chat-frame` fixed/resizable height
//! (`height: var(--chat-frame-height, 420px)`, `min-height: 200px`,
//! `max-height: 85vh`, `resize: vertical`, flex column), `.chat-tabs`,
//! `.chat-tab`, `.chat-tab.is-active`, `.chat-tab-close`,
//! `.chat-tab-panel[hidden] { display: none; }`, scrolling transcript,
//! `.chat-terminal` monospace prompt/composer/role styling, and
//! `.card-agent-tree` / `.card-agent-node` / `.card-agent-running-dot`
//! with a keyframe animation and a `prefers-reduced-motion` guard.
//!
//! **JS (`GET /app.js`)** — a DOM-free `// BEGIN chat-tabs-pure` …
//! `// END chat-tabs-pure` block exposing `chatTabsStateInit`,
//! `chatTabsOpen`, `chatTabsActive`, `chatTabsActivate`, `chatTabsClose`,
//! `chatTabsLabel`, executed below with `node` (fallback `gjs`), plus
//! static wiring assertions for tab switching, entry points, WS stream
//! routing to background session tabs, and card indicators in `renderCard`.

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

const TABS_PURE_BEGIN: &str = "// BEGIN chat-tabs-pure";
const TABS_PURE_END: &str = "// END chat-tabs-pure";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-tabs-layout-{}.sqlite",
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

/// Return the declarations of the first rule whose selector is exactly
/// `selector` (tolerant of extra declarations inside the rule).
fn css_rule<'a>(css: &'a str, selector: &str) -> &'a str {
    let mut search_from = 0;
    while let Some(rel) = css[search_from..].find(selector) {
        let start = search_from + rel;
        let at_rule_start = start == 0
            || css.as_bytes()[start - 1].is_ascii_whitespace()
            || css.as_bytes()[start - 1] == b'}';
        if at_rule_start {
            if let Some(open_rel) = css[start..].find('{') {
                let open = start + open_rel;
                if css[start..open].trim() == selector {
                    if let Some(close_rel) = css[open..].find('}') {
                        return &css[open + 1..open + close_rel];
                    }
                }
            }
        }
        search_from = start + selector.len();
    }
    panic!("missing CSS rule for selector {selector}");
}

fn declaration_value<'a>(block: &'a str, property: &str) -> Option<&'a str> {
    block
        .split(';')
        .map(str::trim)
        .find(|decl| {
            decl.split_once(':')
                .is_some_and(|(prop, _)| prop.trim() == property)
        })
        .and_then(|decl| decl.split_once(':'))
        .map(|(_, value)| value.trim())
}

fn has_declaration(block: &str, property: &str, value: &str) -> bool {
    declaration_value(block, property) == Some(value)
}

/// Extract `function <name>(...) { ... }` with brace matching that ignores
/// braces inside JS string literals and comments.
fn js_function_body<'a>(js: &'a str, name: &str) -> &'a str {
    let marker = format!("function {name}(");
    let start = js
        .find(&marker)
        .unwrap_or_else(|| panic!("expected `{marker}` in /app.js"));
    let open = start
        + js[start..]
            .find('{')
            .unwrap_or_else(|| panic!("expected a body for {name}"));
    let bytes = js.as_bytes();
    let mut i = open;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &js[open..i + 1];
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unterminated body for {name}");
}

fn extract_pure_block(source: &str) -> String {
    let begin = source.find(TABS_PURE_BEGIN).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing `{TABS_PURE_BEGIN}`: the DOM-free chat-tabs \
             pure block must exist, delimited by `{TABS_PURE_BEGIN}` and `{TABS_PURE_END}`"
        )
    });
    let body_start = begin + TABS_PURE_BEGIN.len();
    let end = source[body_start..].find(TABS_PURE_END).unwrap_or_else(|| {
        panic!("static/app.js has `{TABS_PURE_BEGIN}` but is missing `{TABS_PURE_END}`")
    });
    source[body_start..body_start + end].to_string()
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_chat_tabs_pure_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test]
async fn single_page_html_has_top_chat_frame_and_tablist() {
    let app = test_app().await;
    let html = get_ok_text(app, "/").await;

    assert_contains_none(
        &html,
        "GET /",
        &[
            r#"id="session-chat-modal""#,
            r#"id="session-chat-backdrop""#,
            r#"class="session-chat-backdrop""#,
            r#"id="board-now-strip""#,
        ],
    );

    let frame = html
        .find(r#"id="chat-frame""#)
        .expect("index.html should define #chat-frame at the top of the single page");
    let tabs = html
        .find(r#"id="chat-tabs""#)
        .expect("index.html should define #chat-tabs inside #chat-frame");
    let coordinator = html
        .find(r#"id="coordinator-chat-section""#)
        .expect("index.html should keep #coordinator-chat-section inside #chat-frame");
    let session_viewer = html
        .find(r#"id="session-viewer""#)
        .expect("index.html should keep #session-viewer inside #chat-frame as a tab panel");
    let filters = html
        .find(r#"id="board-filters""#)
        .expect("index.html should keep #board-filters on the same page");
    let columns = html
        .find(r#"id="board-columns""#)
        .expect("index.html should keep #board-columns on the same page");
    let board_area = html
        .find(r#"id="board-area""#)
        .expect("index.html should keep #board-area");

    assert!(
        board_area < frame,
        "#chat-frame should live inside #board-area (board area at {board_area}, frame at {frame})"
    );
    assert!(
        frame < filters && frame < columns,
        "chat frame must sit at the top, above board filters/columns (frame at {frame}, filters at {filters}, columns at {columns})"
    );
    assert!(
        frame < tabs && tabs < coordinator && coordinator < session_viewer,
        "#chat-frame should contain #chat-tabs, then coordinator chat, then session tab panel"
    );
    assert!(
        session_viewer < filters,
        "#session-viewer tab panel should be inside the top #chat-frame, not below the board (viewer at {session_viewer}, filters at {filters})"
    );

    let frame_tag = tag_containing_id(&html, "chat-frame");
    assert!(
        frame_tag.contains("chat-frame") && frame_tag.contains("chat-terminal"),
        "#chat-frame should carry the chat-frame chat-terminal classes; tag was {frame_tag:?}"
    );

    let tabs_tag = tag_containing_id(&html, "chat-tabs");
    assert!(
        tabs_tag.contains(r#"role="tablist""#),
        "#chat-tabs should carry role=\"tablist\"; tag was {tabs_tag:?}"
    );

    let coordinator_tab = tag_containing_id(&html, "chat-tab-coordinator");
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
        "the coordinator tab must not be closable; tag was {coordinator_tab:?}"
    );

    let viewer_tag = tag_containing_id(&html, "session-viewer");
    assert!(
        viewer_tag.contains(r#"role="region""#) || viewer_tag.contains(r#"role="tabpanel""#),
        "#session-viewer should be a non-modal tab panel/region; tag was {viewer_tag:?}"
    );
    assert!(
        !viewer_tag.contains(r#"role="dialog""#) && !viewer_tag.contains(r#"aria-modal="true""#),
        "#session-viewer must no longer be a modal dialog; tag was {viewer_tag:?}"
    );
}

#[tokio::test]
async fn css_chat_frame_tabs_and_terminal_look() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;

    assert_contains_none(
        &css,
        "GET /style.css",
        &[
            ".session-chat-backdrop",
            ".session-chat-modal",
            "#board-now-strip",
            ".now-chip",
        ],
    );

    let frame = css_rule(&css, ".chat-frame");
    let height = declaration_value(frame, "height").unwrap_or_else(|| {
        panic!(".chat-frame must declare a fixed/resizable height; rule: {frame}")
    });
    assert!(
        height.starts_with("var(--") && height.contains("px"),
        ".chat-frame height should be a resizable custom property with a px fallback \
         (e.g. var(--chat-frame-height, 420px)); got {height:?}"
    );
    assert!(
        has_declaration(frame, "min-height", "200px"),
        ".chat-frame needs a minimum height; rule: {frame}"
    );
    assert!(
        has_declaration(frame, "max-height", "85vh"),
        ".chat-frame needs a viewport-relative maximum height; rule: {frame}"
    );
    assert!(
        has_declaration(frame, "resize", "vertical"),
        ".chat-frame should be vertically resizable; rule: {frame}"
    );
    assert!(
        has_declaration(frame, "display", "flex")
            && has_declaration(frame, "flex-direction", "column"),
        ".chat-frame should lay out tabs, transcript and composer vertically; rule: {frame}"
    );

    let tabs = css_rule(&css, ".chat-tabs");
    assert!(
        has_declaration(tabs, "display", "flex"),
        ".chat-tabs should be a flex row of tab buttons; rule: {tabs}"
    );
    let tab = css_rule(&css, ".chat-tab");
    assert!(
        declaration_value(tab, "display").is_some(),
        ".chat-tab should declare a display mode; rule: {tab}"
    );
    let active_tab = css_rule(&css, ".chat-tab.is-active");
    assert!(
        active_tab.contains("var(--accent)") || active_tab.contains("var(--text)"),
        ".chat-tab.is-active should visibly highlight the active tab; rule: {active_tab}"
    );
    let close = css_rule(&css, ".chat-tab-close");
    assert!(
        close.contains("cursor: pointer"),
        ".chat-tab-close should be a clickable close affordance; rule: {close}"
    );
    let hidden_panel = css_rule(&css, ".chat-tab-panel[hidden]");
    assert!(
        has_declaration(hidden_panel, "display", "none"),
        "hidden tab panels must not be displayed; rule: {hidden_panel}"
    );

    let transcript = css_rule(&css, ".chat-frame .chat-shell-transcript");
    assert!(
        has_declaration(transcript, "overflow-y", "auto"),
        "the top chat frame transcript should scroll inside the frame; rule: {transcript}"
    );
    assert!(
        has_declaration(transcript, "flex", "1") && has_declaration(transcript, "min-height", "0"),
        "the top chat frame transcript should fill the frame and be shrinkable; rule: {transcript}"
    );

    let terminal = css_rule(&css, ".chat-terminal");
    assert!(
        terminal.contains("var(--font-mono)") || terminal.contains("ui-monospace"),
        ".chat-terminal should use monospace terminal typography; rule: {terminal}"
    );
    let composer = css_rule(
        &css,
        ".chat-terminal .chat-shell-composer, .chat-terminal .chat-composer",
    );
    assert!(
        composer.contains("var(--font-mono)") || composer.contains("ui-monospace"),
        "chat terminal composer should use monospace styling; rule: {composer}"
    );
    let input = css_rule(
        &css,
        ".chat-terminal .chat-shell-input, .chat-terminal textarea",
    );
    assert!(
        input.contains("var(--font-mono)") || input.contains("ui-monospace"),
        "chat terminal prompt input should use monospace styling; rule: {input}"
    );
    let role = css_rule(&css, ".chat-terminal .chat-message-role");
    assert!(
        role.contains("var(--font-mono)") || role.contains("color:") || role.contains("text-transform:"),
        ".chat-terminal .chat-message-role should style role/agent labels like a terminal; rule: {role}"
    );
    assert!(
        css.contains("@keyframes chat-") || css.contains("@keyframes terminal-"),
        "style.css should define terminal chat animations"
    );
}

#[tokio::test]
async fn css_card_agent_indicators() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;
    assert_contains_all(
        &css,
        "GET /style.css",
        &[
            ".card-agent-tree",
            ".card-agent-node",
            ".card-agent-running-dot",
            ".model-logo",
            "@media (prefers-reduced-motion",
            "@keyframes",
        ],
    );
    let dot = css_rule(&css, ".card-agent-running-dot");
    assert!(
        dot.contains("animation:") || dot.contains("box-shadow:") || dot.contains("background:"),
        ".card-agent-running-dot should style the running indicator; rule: {dot}"
    );
    assert!(
        css.contains("@keyframes card-agent-"),
        "style.css should define a card-agent animation keyframe"
    );
}

/// DOM-free chat tab state helpers live inside `// BEGIN chat-tabs-pure` …
/// `// END chat-tabs-pure` in `static/app.js` and are executed here with
/// `node` (fallback `gjs`, same pattern as `tests/quick_view_pure.rs`).
#[tokio::test]
async fn chat_tabs_pure_helpers_contract() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let block = extract_pure_block(&js);

    // Runtime state fields must be part of the pure tab model so switching
    // tabs can preserve transcript/draft/attachments/scroll position.
    assert_contains_all(
        &block,
        "chat-tabs-pure block",
        &["messages", "draft", "attachments", "scrollTop", "activeId"],
    );

    let harness = format!("{block}\n{TABS_HARNESS_JS}\n");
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
                        "skipping chat_tabs_pure_helpers_contract: neither `node` nor `gjs` \
                         found in PATH"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs` for chat-tabs harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for chat-tabs harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("CHAT_TABS_PURE_OK") {
        panic!(
            "chat-tabs pure harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }
    let _ = std::fs::remove_file(&harness_path);
}

#[tokio::test]
async fn app_js_wires_top_chat_tabs_and_removes_modal_flow() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;

    assert_contains_none(
        &js,
        "GET /app.js",
        &["session-chat-modal", "session-chat-backdrop"],
    );

    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "Implementer",
            "Reviewer",
            "Subagent",
            "chatTabsState",
            "renderChatTabs",
            "activateChatTab",
            "closeChatTab",
            "data-chat-tab",
            "chat-frame",
        ],
    );
    assert!(
        js.contains("openChatTab") || js.contains("openSessionTab"),
        "GET /app.js should define openChatTab or openSessionTab to open/focus session tabs"
    );

    for name in [
        "openCardSessionChat",
        "openSessionChatModal",
        "openSessionById",
    ] {
        let body = js_function_body(&js, name);
        assert!(
            body.contains("openChatTab")
                || body.contains("openSessionTab")
                || body.contains("activateChatTab"),
            "{name} should open or focus a top chat tab; body was:\n{body}"
        );
        assert!(
            !body.contains("role=\"dialog\"") && !body.contains("aria-modal"),
            "{name} must not turn the session surface back into a modal; body was:\n{body}"
        );
    }

    // Drawer open/close and new-card form must no longer tear down the
    // session chat surface.
    for name in ["openDrawer", "closeDrawer", "openNewCardForm"] {
        let body = js_function_body(&js, name);
        assert_contains_none(
            body,
            &format!("{name}()"),
            &["closeSessionViewer", "stopSessionViewerAutoRefresh"],
        );
    }

    // Tab state restores per-tab composer/transcript/scroll state on switch.
    let activate = js_function_body(&js, "activateChatTab");
    assert!(
        activate.contains("chatTabsState"),
        "activateChatTab should read the per-tab chatTabsState; body was:\n{activate}"
    );
    assert!(
        activate.contains("draft")
            || activate.contains("attachments")
            || activate.contains("scrollTop"),
        "activateChatTab should restore per-tab composer/transcript/scroll state; body was:\n{activate}"
    );

    // Live WebSocket session_event updates must reach the matching session
    // tab's state even while another tab is active.
    let stream = js_function_body(&js, "handleSessionStreamEvent");
    assert!(
        stream.contains("chatTabsState"),
        "handleSessionStreamEvent should route updates through per-tab chatTabsState \
         so background session tabs keep their transcripts; body was:\n{stream}"
    );
    assert!(
        stream.contains("sessionId") || stream.contains("session_id"),
        "handleSessionStreamEvent should match stream events to a tab's session id; \
         body was:\n{stream}"
    );

    // "Jump into session" entry points must open/focus tabs, not a modal.
    let render_card = js_function_body(&js, "renderCard");
    assert!(
        render_card.contains("openCardSessionChat") && render_card.contains("Jump into session"),
        "renderCard should keep the Jump into session entry point wired to openCardSessionChat; \
         body was:\n{render_card}"
    );
    assert!(
        js.contains("drawer-view-session-btn") && js.contains("openCardSessionChat"),
        "GET /app.js should wire the drawer's Jump into session button to openCardSessionChat"
    );
}

#[tokio::test]
async fn render_card_folds_agent_tree_and_live_subagents_into_tickets() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;

    assert_contains_none(
        &js,
        "GET /app.js",
        &[
            "renderBoardNowStrip",
            "board-now-strip",
            "now-chip",
            "now-agent-node",
        ],
    );

    // Definition + call site of the quick-view helpers (now wired from
    // renderCard / the card indicator renderer, not the removed strip).
    for name in [
        "quickViewTree(",
        "quickViewTicketKey(",
        "modelLogoInfo(",
        "quickViewRoleLabel(",
        "quickViewMotionClass(",
    ] {
        let count = js.matches(name).count();
        assert!(
            count >= 2,
            "static/app.js must call {name} from the card indicator renderer \
             (definition + call site), found {count} occurrence(s)"
        );
    }

    let render_card = js_function_body(&js, "renderCard");
    assert_contains_all(
        render_card,
        "renderCard()",
        &[
            "quickViewTree",
            "quickViewTicketKey",
            "modelLogoInfo",
            "quickViewRoleLabel",
            "quickViewMotionClass",
            "card-agent-tree",
            "card-agent-node",
            "card-agent-running-dot",
            "running-badge",
            "child-session-badge",
            "data-role",
            "data-session-id",
            "cardIsInProgress",
        ],
    );
}

/// Assertions appended to the extracted DOM-free `chat-tabs-pure` block.
const TABS_HARNESS_JS: &str = r#"
(function () {
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }

  // --- labels -----------------------------------------------------------
  assertEq(chatTabsLabel({ ticket_key: "OPENCO-177", title: "Single page chat" }),
    "OPENCO-177 · Single page chat", "label key + title");
  assertEq(chatTabsLabel({ ticketKey: "ABC-7", title: "Fix" }),
    "ABC-7 · Fix", "label camelCase key");
  assertEq(chatTabsLabel({ ticket_key: "ABC-7" }), "ABC-7", "label key only");
  assertEq(chatTabsLabel({ title: "Just a title" }), "Just a title", "label title only");
  assertEq(chatTabsLabel({ id: "coordinator", kind: "coordinator" }),
    "Coordinator", "coordinator label");
  assertEq(chatTabsLabel({ id: "sess-fallback" }), "sess-fallback", "label fallback");

  // --- init -------------------------------------------------------------
  var state = chatTabsStateInit();
  assertEq(state.tabs.length, 1, "init one tab");
  assertEq(state.activeId, "coordinator", "init active coordinator");
  assertEq(state.tabs[0].closable, false, "coordinator non-closable");
  assertEq(state.tabs[0].active, true, "coordinator active flag");
  assertEq(chatTabsActive(state).id, "coordinator", "chatTabsActive coordinator");
  assertEq(chatTabsStateInit().tabs.length, 1, "init returns fresh state");

  // --- open multiple session tabs ---------------------------------------
  var a = chatTabsOpen(state, {
    id: "sess-a", kind: "session", ticket_key: "OPENCO-1",
    title: "Alpha", sessionId: "sess-a"
  });
  assertEq(state.tabs.length, 2, "opened first session tab");
  assertEq(a.label, "OPENCO-1 · Alpha", "first session tab label");
  assertEq(a.closable, true, "session tab closable");
  assertEq(a.active, true, "session tab active flag");
  assertEq(state.tabs[0].active, false, "coordinator deactivated");
  assertEq(state.activeId, "sess-a", "active is first session");
  assertEq(chatTabsActive(state).id, "sess-a", "chatTabsActive session A");
  assertEq(a.messages.length, 0, "new tab messages default");
  assertEq(a.draft, "", "new tab draft default");
  assertEq(a.attachments.length, 0, "new tab attachments default");

  var b = chatTabsOpen(state, {
    id: "sess-b", kind: "session", ticket_key: "OPENCO-2",
    title: "Beta", sessionId: "sess-b"
  });
  assertEq(state.tabs.length, 3, "opened second session tab");
  assertEq(b.label, "OPENCO-2 · Beta", "second session tab label");
  assertEq(state.activeId, "sess-b", "active is second session");
  assertEq(a.active, false, "A deactivated when B opens");

  // --- per-tab runtime state survives switching -------------------------
  a.messages = [{ role: "user", text: "hello A" }];
  a.draft = "draft A";
  a.attachments = [{ name: "a.txt" }];
  a.scrollTop = 120;
  b.messages = [{ role: "user", text: "hello B" }];
  b.draft = "draft B";
  b.attachments = [{ name: "b.txt" }];
  b.scrollTop = 340;

  assertEq(chatTabsActivate(state, "sess-a").draft, "draft A", "switch to A restores draft");
  assertEq(chatTabsActive(state).messages[0].text, "hello A", "switch to A restores messages");
  assertEq(chatTabsActive(state).attachments[0].name, "a.txt", "switch to A restores attachments");
  assertEq(chatTabsActive(state).scrollTop, 120, "switch to A restores scroll");
  assertEq(b.active, false, "B deactivated");

  assertEq(chatTabsActivate(state, "sess-b").draft, "draft B", "switch to B restores draft");
  assertEq(chatTabsActive(state).messages[0].text, "hello B", "switch to B restores messages");
  assertEq(chatTabsActive(state).attachments[0].name, "b.txt", "switch to B restores attachments");
  assertEq(chatTabsActive(state).scrollTop, 340, "switch to B restores scroll");
  assertEq(chatTabsActivate(state, "missing"), b, "unknown activate is a no-op");

  // --- reopening same card/session focuses existing tab without loss -----
  var reopened = chatTabsOpen(state, {
    id: "sess-a", ticket_key: "OPENCO-1", title: "Alpha updated"
  });
  assertEq(state.tabs.length, 3, "reopen does not duplicate tab");
  assertEq(reopened, a, "reopen returns the same tab object");
  assertEq(state.activeId, "sess-a", "reopen focuses existing tab");
  assertEq(reopened.draft, "draft A", "reopen keeps draft");
  assertEq(reopened.messages.length, 1, "reopen keeps messages");
  assertEq(reopened.attachments.length, 1, "reopen keeps attachments");
  assertEq(reopened.scrollTop, 120, "reopen keeps scroll");
  assertEq(reopened.label, "OPENCO-1 · Alpha updated", "reopen refreshes label");

  // --- close refuses coordinator / non-closable / unknown ----------------
  assertEq(chatTabsClose(state, "coordinator"), false, "cannot close coordinator");
  assertEq(chatTabsClose(state, "unknown"), false, "cannot close unknown");
  var pinned = chatTabsOpen(state, { id: "pinned", closable: false, label: "Pinned" });
  assertEq(pinned.closable, false, "explicitly non-closable tab");
  assertEq(chatTabsClose(state, "pinned"), false, "cannot close non-closable tab");
  assertEq(state.activeId, "pinned", "active unchanged after refused close");

  // --- closing active falls back to a sane neighbor ---------------------
  assertEq(chatTabsActivate(state, "sess-a").id, "sess-a", "activate A before close");
  assertEq(chatTabsClose(state, "sess-a"), true, "close active A");
  assertEq(state.tabs.length, 3, "A removed");
  assertEq(state.activeId, "coordinator", "active falls back to neighbor/coordinator");
  assertEq(chatTabsActive(state).active, true, "new active tab flagged active");
  assertEq(chatTabsActive(state).id, "coordinator", "active is coordinator");

  // --- closing inactive / last session ---------------------------------
  assertEq(chatTabsActivate(state, "sess-b").id, "sess-b", "activate B");
  assertEq(chatTabsClose(state, "pinned"), false, "pinned still non-closable");
  assertEq(state.activeId, "sess-b", "active unchanged by refused close");
  assertEq(chatTabsClose(state, "sess-b"), true, "close active B");
  assertEq(state.activeId, "coordinator", "falls back to coordinator");
  assertEq(state.tabs.length, 2, "only coordinator and the non-closable pinned tab remain");
  assertEq(chatTabsClose(state, "coordinator"), false, "coordinator still protected");

  if (typeof print === "function") {
    print("CHAT_TABS_PURE_OK");
  } else {
    console.log("CHAT_TABS_PURE_OK");
  }
})();
"#;

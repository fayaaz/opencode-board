//! RED-phase contract test for the board chat command palette (OpenCode TUI
//! Ctrl+P parity), additive to OPENCO-177/178 chat parity.
//!
//! Follows `tests/chat_parity_a11y.rs` / `tests/chat_tabs_layout.rs`:
//! `Config::for_test(<temp sqlite>)` + `build_app`, driven with
//! `tower::ServiceExt::oneshot`, fetching `/`, `/app.js` and `/style.css`
//! unauthenticated, plus a DOM-free `node` (fallback `gjs`) harness executing
//! the marked pure block from the served `app.js`.
//!
//! Implementer-facing contract pinned here:
//! - `static/index.html` (one live dialog inside `#chat-frame`, before
//!   `#coordinator-chat-resize-handle`):
//!   `id="chat-command-palette"` with `hidden`, `role="dialog"`,
//!   `aria-modal="true"`, `aria-labelledby="chat-command-palette-title"`;
//!   `id="chat-command-palette-title"`, `id="chat-command-palette-backdrop"`,
//!   `id="chat-command-palette-hint"` (mentions Ctrl+P),
//!   `id="chat-command-palette-search"` (`type="search"`, `role="combobox"`,
//!   `aria-autocomplete="list"`, `aria-haspopup="listbox"`,
//!   `aria-controls="chat-command-palette-list"`, `aria-expanded="false"`,
//!   labelled), `id="chat-command-palette-list"` (`role="listbox"`, labelled),
//!   `id="chat-command-palette-status"` (`role="status"`, `aria-live="polite"`).
//!   Options are rendered as `role="option"` with `aria-selected`, grouped by
//!   `role="group"` / labelled group headings, id pattern
//!   `<listId>-option-<index>`, with right-aligned `.chat-palette-shortcut`.
//! - `static/style.css`: `.chat-palette...` rules placed near the chat rules in
//!   `#chat-frame` / `.chat-frame` region (NOT appended at EOF), a right-aligned
//!   `.chat-palette-shortcut`, `.chat-palette[hidden] { display: none; }`, and
//!   a `@media (prefers-reduced-motion: reduce)` guard disabling
//!   `.chat-palette` animation/transition.
//! - `static/app.js`: `// BEGIN chat-command-palette-pure` …
//!   `// END chat-command-palette-pure` DOM-free helpers
//!   `chatPaletteActionsForSurface`, `chatPaletteFilterActions`,
//!   `chatPaletteGroupActions`, `chatPaletteNavigate`, `chatPaletteAriaState`;
//!   `activeChatPaletteSurface`, `openChatCommandPalette`,
//!   `closeChatCommandPalette`, `renderChatCommandPalette`,
//!   `handleChatCommandPaletteKeydown`, `executeChatCommandPaletteAction`.
//!   Ctrl+P opens the palette for the active chat tab/surface and calls
//!   `preventDefault()`; Esc closes and restores focus to that tab's composer;
//!   Tab is trapped inside the dialog; arrow/Home/End/PageUp/PageDown/Enter
//!   keyboard navigation works with no mouse. Actions reuse existing flows and
//!   TUI-only actions explain themselves honestly instead of faking success.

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

const PALETTE_PURE_BEGIN: &str = "// BEGIN chat-command-palette-pure";
const PALETTE_PURE_END: &str = "// END chat-command-palette-pure";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-terminal-palette-{}.sqlite",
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

fn snippet(region: &str) -> String {
    let trimmed = region.trim();
    if trimmed.chars().count() > 1400 {
        format!("{}…", trimmed.chars().take(1400).collect::<String>())
    } else {
        trimmed.to_owned()
    }
}

fn assert_contains_all(region: &str, context: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !region.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{context} should contain all of {needles:?}; missing: {missing:?} \
         (region excerpt:\n{})",
        snippet(region)
    );
}

/// Return the opening `<…>` tag that contains `id="<id>"`.
fn tag_containing_id(body: &str, id: &str) -> String {
    let needle = format!("id=\"{id}\"");
    let pos = body.find(&needle).unwrap_or_else(|| {
        panic!("index.html should contain {needle} (chat command palette markup missing)")
    });
    let start = body[..pos]
        .rfind('<')
        .unwrap_or_else(|| panic!("tag carrying {needle} has no opening '<' before it"));
    let end_rel = body[pos..]
        .find('>')
        .unwrap_or_else(|| panic!("tag carrying {needle} has no closing '>' after it"));
    body[start..pos + end_rel + 1].to_string()
}

/// Remove every `<template …>…</template>` span (inert cloned markup).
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
            break;
        };
        rest = &after_open[close_rel + "</template>".len()..];
    }
    result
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

/// Safe (UTF-8 char-boundary aware) byte window starting at `pos`.
fn window_from(body: &str, pos: usize, after: usize) -> &str {
    let mut end = (pos + after).min(body.len());
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[pos..end]
}

/// True when at least one occurrence of `needle` has a following window whose
/// lowercase form contains every lowercased `needles` entry.
fn any_forward_window_contains_ci(
    body: &str,
    needle: &str,
    needles: &[&str],
    after: usize,
) -> bool {
    for (pos, _) in body.match_indices(needle) {
        let window = window_from(body, pos, after).to_lowercase();
        if needles.iter().all(|n| window.contains(&n.to_lowercase())) {
            return true;
        }
    }
    false
}

fn extract_pure_block(source: &str) -> String {
    let begin = source.find(PALETTE_PURE_BEGIN).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing `{PALETTE_PURE_BEGIN}`: the DOM-free \
             chat command palette pure block must exist, delimited by \
             `{PALETTE_PURE_BEGIN}` and `{PALETTE_PURE_END}`"
        )
    });
    let body_start = begin + PALETTE_PURE_BEGIN.len();
    let end = source[body_start..]
        .find(PALETTE_PURE_END)
        .unwrap_or_else(|| {
            panic!("static/app.js has `{PALETTE_PURE_BEGIN}` but is missing `{PALETTE_PURE_END}`")
        });
    source[body_start..body_start + end].to_string()
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_chat_terminal_palette_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// ---------------------------------------------------------------------------
// 1. Accessible palette dialog + combobox/listbox markup in the chat frame
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_command_palette_html_accessible_dialog_and_listbox_contract() {
    let app = test_app().await;
    let html = get_ok_text(app, "/").await;
    let live = strip_template_content(&html);

    for id in [
        "chat-command-palette",
        "chat-command-palette-title",
        "chat-command-palette-backdrop",
        "chat-command-palette-hint",
        "chat-command-palette-search",
        "chat-command-palette-list",
        "chat-command-palette-status",
    ] {
        let needle = format!("id=\"{id}\"");
        assert_eq!(
            live.matches(&needle).count(),
            1,
            "index.html should contain exactly one live {needle} for the chat command palette"
        );
    }

    let dialog = tag_containing_id(&live, "chat-command-palette");
    for needle in [
        r#"hidden"#,
        r#"role="dialog""#,
        r#"aria-modal="true""#,
        r#"aria-labelledby="chat-command-palette-title""#,
    ] {
        assert!(
            dialog.contains(needle),
            "#chat-command-palette should carry {needle}; tag was {dialog:?}"
        );
    }

    let search = tag_containing_id(&live, "chat-command-palette-search");
    for needle in [
        r#"type="search""#,
        r#"role="combobox""#,
        r#"aria-autocomplete="list""#,
        r#"aria-haspopup="listbox""#,
        r#"aria-controls="chat-command-palette-list""#,
        r#"aria-expanded="false""#,
        "aria-label=",
        "autocomplete=\"off\"",
    ] {
        assert!(
            search.contains(needle),
            "#chat-command-palette-search should carry {needle}; tag was {search:?}"
        );
    }

    let list = tag_containing_id(&live, "chat-command-palette-list");
    for needle in [r#"role="listbox""#, "aria-label="] {
        assert!(
            list.contains(needle),
            "#chat-command-palette-list should carry {needle}; tag was {list:?}"
        );
    }

    let status = tag_containing_id(&live, "chat-command-palette-status");
    assert!(
        status.contains(r#"role="status""#) && status.contains(r#"aria-live="polite""#),
        "#chat-command-palette-status must expose a polite status role for \
         unsupported-action explanations; tag was {status:?}"
    );

    let hint = tag_containing_id(&live, "chat-command-palette-hint");
    assert!(
        hint.to_lowercase().contains("ctrl+p"),
        "#chat-command-palette-hint should mention Ctrl+P; tag was {hint:?}"
    );

    let frame = live
        .find(r#"id="chat-frame""#)
        .expect("index.html should define #chat-frame");
    let palette = live
        .find(r#"id="chat-command-palette""#)
        .expect("checked above");
    let resize = live
        .find(r#"id="coordinator-chat-resize-handle""#)
        .expect("index.html should keep #coordinator-chat-resize-handle");
    assert!(
        frame < palette && palette < resize,
        "#chat-command-palette should live inside #chat-frame before the resize handle \
         (frame={frame}, palette={palette}, resize={resize})"
    );
}

// ---------------------------------------------------------------------------
// 2. CSS placed near chat rules, short hints right-aligned, reduced motion
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_command_palette_css_near_chat_rules_with_right_aligned_shortcuts_and_reduced_motion()
{
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;

    let frame_pos = css
        .find(".chat-frame")
        .expect("style.css should keep .chat-frame chat rules");
    let palette_pos = css.find(".chat-palette").unwrap_or_else(|| {
        panic!("style.css should define .chat-palette... rules for the chat command palette")
    });
    let later_marker = css
        .find("/* Board search + label/agent filters")
        .expect("style.css should keep the later board filter section marker");
    assert!(
        frame_pos < palette_pos && palette_pos < later_marker,
        "new .chat-palette CSS must sit near the #chat-frame / chat rules, not \
         appended after unrelated trailing sections (frame={frame_pos}, \
         palette={palette_pos}, later section={later_marker})"
    );

    for selector in [
        ".chat-palette",
        ".chat-palette-backdrop",
        ".chat-palette-panel",
        ".chat-palette-search",
        ".chat-palette-group",
        ".chat-palette-list",
        ".chat-palette-option",
        ".chat-palette-option.is-active",
        ".chat-palette-shortcut",
        ".chat-palette-status",
        ".chat-palette[hidden]",
    ] {
        let _ = css_rule(&css, selector);
    }

    let hidden = css_rule(&css, ".chat-palette[hidden]");
    assert!(
        hidden.replace(' ', "").contains("display:none"),
        ".chat-palette[hidden] must hide the palette; rule: {hidden}"
    );

    let shortcut = css_rule(&css, ".chat-palette-shortcut");
    assert!(
        shortcut.contains("margin-left: auto") || shortcut.contains("text-align: right"),
        ".chat-palette-shortcut must right-align keyboard shortcut hints; rule: {shortcut}"
    );

    // Reduced-motion safety: the later reduced-motion media query must
    // explicitly disable animation and transition on the palette.
    let reduced = css[palette_pos..]
        .find("@media (prefers-reduced-motion: reduce)")
        .map(|rel| palette_pos + rel)
        .unwrap_or_else(|| {
            panic!(
                "style.css should keep a @media (prefers-reduced-motion: reduce) \
                    guard after the chat rules covering .chat-palette"
            )
        });
    let reduced_end = css[reduced..]
        .find("\n}")
        .map(|rel| reduced + rel + 2)
        .unwrap_or(css.len());
    let reduced_block = &css[reduced..reduced_end];
    assert!(
        reduced_block.contains(".chat-palette")
            && reduced_block.contains("animation: none")
            && reduced_block.contains("transition: none"),
        "the reduced-motion media query must disable .chat-palette animation \
         and transition; block was:\n{}",
        snippet(reduced_block)
    );
}

// ---------------------------------------------------------------------------
// 3. DOM-free pure palette helpers executed under node / gjs
// ---------------------------------------------------------------------------

const PALETTE_HARNESS_JS: &str = r#"
(function () {
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }
  function ids(list) {
    var out = [];
    for (var i = 0; i < list.length; i += 1) out.push(list[i].id);
    return out;
  }

  var coord = chatPaletteActionsForSurface("coordinator");
  var sess = chatPaletteActionsForSurface("session");
  assertTrue(Array.isArray(coord) && Array.isArray(sess), "catalogs are arrays");
  assertTrue(coord.length >= 12 && sess.length >= 12, "both surfaces have a full action catalog");
  assertTrue(chatPaletteActionsForSurface("coordinator") !== coord, "fresh catalog array");

  // Required board-relevant actions on both surfaces.
  var required = [
    "switch-chat-tab", "switch-agent", "switch-model", "project-settings",
    "refresh", "new-session", "compact", "undo", "redo", "help",
    "shell-mode", "copy-session-id", "open-in-opencode", "jump-latest",
    "tui-theme"
  ];
  for (var r = 0; r < required.length; r += 1) {
    var id = required[r];
    assertTrue(ids(coord).indexOf(id) >= 0, "coordinator action " + id);
    assertTrue(ids(sess).indexOf(id) >= 0, "session action " + id);
  }
  // Every action has a label, group, and a non-empty shortcut hint (or "" for none).
  var all = coord.concat(sess);
  for (var j = 0; j < all.length; j += 1) {
    var a = all[j];
    assertTrue(typeof a.id === "string" && a.id.length > 0, "action id");
    assertTrue(typeof a.label === "string" && a.label.trim().length > 0, "action label " + a.id);
    assertTrue(typeof a.group === "string" && a.group.trim().length > 0, "action group " + a.id);
    assertTrue(typeof a.shortcut === "string", "action shortcut " + a.id);
  }

  // Per-surface isolation: session-only and coordinator-only actions stay put.
  assertTrue(ids(sess).indexOf("card-diff") >= 0, "session card-diff");
  assertTrue(ids(sess).indexOf("session-info") >= 0, "session session-info");
  assertEq(coord.filter(function (a) { return a.id === "card-diff" || a.id === "session-info"; }).length,
    0, "coordinator catalog has no session-only actions");
  assertTrue(ids(coord).indexOf("switch-coordinator-session") >= 0, "coordinator session selector");
  assertEq(sess.filter(function (a) { return a.id === "switch-coordinator-session"; }).length,
    0, "session catalog has no coordinator-only session selector");

  // Honest unsupported / TUI-only explanation path.
  var unsupported = all.filter(function (a) { return a.unsupported === true; });
  assertTrue(unsupported.length >= 1, "at least one explicitly unsupported TUI-only action");
  for (var u = 0; u < unsupported.length; u += 1) {
    assertTrue(typeof unsupported[u].reason === "string" && unsupported[u].reason.trim().length >= 12,
      "unsupported action " + unsupported[u].id + " has an explanatory reason");
  }

  // -- filtering -----------------------------------------------------------
  assertEq(chatPaletteFilterActions(sess, "").length, sess.length, "empty query keeps all");
  var diffHits = chatPaletteFilterActions(sess, "DIFF");
  assertTrue(ids(diffHits).indexOf("card-diff") >= 0, "case-insensitive label match");
  assertTrue(diffHits.every(function (a) { return a.id === "card-diff"; }), "narrow filter result");
  var compactHits = chatPaletteFilterActions(sess, "  compact ");
  assertTrue(ids(compactHits).indexOf("compact") >= 0, "trimmed query match");
  assertEq(chatPaletteFilterActions(sess, "zzzz-no-such-command").length, 0, "unmatched query");
  // Order is preserved.
  var groupedSource = sess.slice(0, 4);
  assertEq(ids(chatPaletteFilterActions(groupedSource, "")), ids(groupedSource), "filter preserves order");

  // -- grouping ------------------------------------------------------------
  var groups = chatPaletteGroupActions(sess);
  assertTrue(Array.isArray(groups) && groups.length >= 3, "actions grouped into labelled sections");
  var seen = {};
  var count = 0;
  for (var g = 0; g < groups.length; g += 1) {
    assertTrue(typeof groups[g].group === "string" && groups[g].group.length > 0, "group label");
    assertTrue(Array.isArray(groups[g].items) && groups[g].items.length > 0, "group items");
    assertTrue(!seen[groups[g].group], "group appears once: " + groups[g].group);
    seen[groups[g].group] = true;
    count += groups[g].items.length;
  }
  assertEq(count, sess.length, "grouping loses no actions");

  // -- navigation ----------------------------------------------------------
  assertEq(chatPaletteNavigate(0, "ArrowDown", 5, 8), 1, "ArrowDown increments");
  assertEq(chatPaletteNavigate(4, "ArrowDown", 5, 8), 0, "ArrowDown wraps to first");
  assertEq(chatPaletteNavigate(0, "ArrowUp", 5, 8), 4, "ArrowUp wraps to last");
  assertEq(chatPaletteNavigate(-1, "ArrowDown", 5, 8), 0, "ArrowDown from -1 picks first");
  assertEq(chatPaletteNavigate(-1, "ArrowUp", 5, 8), 4, "ArrowUp from -1 picks last");
  assertEq(chatPaletteNavigate(2, "Home", 5, 8), 0, "Home picks first");
  assertEq(chatPaletteNavigate(2, "End", 5, 8), 4, "End picks last");
  assertEq(chatPaletteNavigate(0, "PageDown", 20, 8), 8, "PageDown advances by page");
  assertEq(chatPaletteNavigate(19, "PageDown", 20, 8), 19, "PageDown clamps at end");
  assertEq(chatPaletteNavigate(19, "PageUp", 20, 8), 11, "PageUp retreats by page");
  assertEq(chatPaletteNavigate(0, "PageUp", 20, 8), 0, "PageUp clamps at start");
  assertEq(chatPaletteNavigate(0, "PageDown", 20), 8, "default page size is 8");
  assertEq(chatPaletteNavigate(2, "ArrowDown", 0, 8), -1, "empty list has no active index");
  assertEq(chatPaletteNavigate(2, "Enter", 5, 8), 2, "unknown key leaves active index");

  // -- aria state ----------------------------------------------------------
  var listId = "chat-command-palette-list";
  var allOptionIds = [
    "chat-command-palette-list-option-0",
    "chat-command-palette-list-option-1",
    "chat-command-palette-list-option-2"
  ];
  var ariaOpen = chatPaletteAriaState(listId, 3, 1, true);
  assertEq(ariaOpen.expanded, true, "aria expanded when open with items");
  assertEq(ariaOpen.activeDescendant, allOptionIds[1], "aria active descendant");
  assertEq(ariaOpen.optionIds, allOptionIds, "aria option ids");
  var ariaWrap = chatPaletteAriaState(listId, 3, 4, true);
  assertEq(ariaWrap.activeDescendant, "chat-command-palette-list-option-1", "aria active wraps");
  var ariaClosed = chatPaletteAriaState(listId, 3, 1, false);
  assertEq(ariaClosed.expanded, false, "aria collapsed when closed");
  assertEq(ariaClosed.activeDescendant, "", "aria active descendant cleared when closed");
  var ariaEmpty = chatPaletteAriaState(listId, 0, 0, true);
  assertEq(ariaEmpty.expanded, false, "aria collapsed with zero items");
  assertEq(ariaEmpty.optionIds, [], "aria option ids empty");

  if (typeof print === "function") {
    print("CHAT_TERMINAL_PALETTE_OK");
  } else {
    console.log("CHAT_TERMINAL_PALETTE_OK");
  }
})();
"#;

#[tokio::test]
async fn chat_command_palette_pure_helpers_contract() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let block = extract_pure_block(&js);
    assert_contains_all(
        &block,
        "chat-command-palette-pure block",
        &[
            "function chatPaletteActionsForSurface(",
            "function chatPaletteFilterActions(",
            "function chatPaletteGroupActions(",
            "function chatPaletteNavigate(",
            "function chatPaletteAriaState(",
        ],
    );

    let harness = format!("{block}\n{PALETTE_HARNESS_JS}\n");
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
                        "skipping chat_command_palette_pure_helpers_contract: \
                         neither `node` nor `gjs` found in PATH"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs` for the palette harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the palette harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("CHAT_TERMINAL_PALETTE_OK") {
        panic!(
            "chat command palette pure harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }
    let _ = std::fs::remove_file(&harness_path);
}

// ---------------------------------------------------------------------------
// 4. Static JS wiring: Ctrl+P, keyboard, focus trap/restore, flow reuse
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_wires_ctrl_p_palette_keyboard_focus_and_existing_flows() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;

    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            PALETTE_PURE_BEGIN,
            PALETTE_PURE_END,
            "activeChatPaletteSurface",
            "openChatCommandPalette",
            "closeChatCommandPalette",
            "renderChatCommandPalette",
            "handleChatCommandPaletteKeydown",
            "executeChatCommandPaletteAction",
            "chatPaletteActionsForSurface(",
            "chatPaletteFilterActions(",
            "chatPaletteGroupActions(",
            "chatPaletteNavigate(",
            "chatPaletteAriaState(",
        ],
    );

    // Ctrl+P opens the palette for the active chat tab and prevents browser print.
    assert!(
        any_forward_window_contains_ci(
            &js,
            "ctrlKey",
            &["preventDefault()", "openChatCommandPalette", "\"p\""],
            700
        ),
        "GET /app.js must bind Ctrl+P to openChatCommandPalette with preventDefault() \
         (so browser print does not fire)"
    );

    let active_surface = js_function_body(&js, "activeChatPaletteSurface");
    assert_contains_all(
        active_surface,
        "activeChatPaletteSurface()",
        &["chatTabsActive(chatTabsState)", "coordinator", "session"],
    );

    let open = js_function_body(&js, "openChatCommandPalette");
    assert_contains_all(
        open,
        "openChatCommandPalette()",
        &[
            "activeChatPaletteSurface",
            "chat-command-palette-search",
            "renderChatCommandPalette",
            "hidden = false",
            ".focus()",
        ],
    );

    let close = js_function_body(&js, "closeChatCommandPalette");
    assert_contains_all(
        close,
        "closeChatCommandPalette()",
        &["hidden = true", ".focus()"],
    );
    assert!(
        close.contains("chatComposerInputEl")
            || (close.contains("coordinator-chat-input") && close.contains("session-chat-input")),
        "closeChatCommandPalette must restore focus to the active tab's composer; body was:\n{}",
        snippet(close)
    );

    let keydown = js_function_body(&js, "handleChatCommandPaletteKeydown");
    assert_contains_all(
        keydown,
        "handleChatCommandPaletteKeydown()",
        &[
            "Escape",
            "closeChatCommandPalette",
            "Enter",
            "ArrowUp",
            "ArrowDown",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "Tab",
            "focusable",
            "chatPaletteNavigate",
            "executeChatCommandPaletteAction",
            "preventDefault()",
            ".focus()",
        ],
    );

    let render = js_function_body(&js, "renderChatCommandPalette");
    assert_contains_all(
        render,
        "renderChatCommandPalette()",
        &[
            "chatPaletteFilterActions",
            "chatPaletteGroupActions",
            "chatPaletteAriaState",
            "aria-selected",
            "aria-activedescendant",
            "aria-expanded",
            "role\", \"option\"",
            "chat-palette-shortcut",
            "chat-palette-group",
            "unsupported",
        ],
    );

    // Actions dispatch through the existing board flows, not parallel backends.
    let execute = js_function_body(&js, "executeChatCommandPaletteAction");
    assert_contains_all(
        execute,
        "executeChatCommandPaletteAction()",
        &[
            "activateChatTab",
            "activateCoordinatorChatSession",
            "openChatTab",
            "populateChatModelSelect",
            "chat-model-save-btn",
            "openProjectSettingsModal",
            "drawer-view-diff-btn",
            "loadSessionInfo",
            "loadSessionMessages",
            "coordinator-chat-clear-btn",
            "submitChatSlashCommand",
            "handleOpenInOpenCodeAction",
            "copyChatText",
            "chatShellScrollToBottom",
            "setMessage",
            "unsupported",
            "reason",
            "chat-command-palette-status",
        ],
    );
}

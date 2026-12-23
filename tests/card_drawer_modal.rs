//! RED-phase static-contract tests for the card drawer becoming a
//! bigger modal with the description shown parsed (Markdown preview)
//! by default.
//!
//! Follows the existing static-contract harness style
//! (`tests/board_columns.rs`, `tests/chat_parity_a11y.rs`,
//! `tests/card_description_markdown.rs`): in-process Axum app via
//! `Config::for_test(<temp sqlite>)` + `build_app`, driven with
//! `tower::ServiceExt::oneshot`, fetching `/`, `/app.js`, `/style.css`
//! unauthenticated. No browser, network, or real OpenCode is needed.
//!
//! Implementer-facing contract pinned here:
//! - HTML: `#card-drawer` is `role="dialog"` + `aria-modal="true"` +
//!   `aria-labelledby="drawer-heading"`; a hidden-by-default
//!   `#card-drawer-backdrop` exists exactly once; the initial editor
//!   markup shows the parsed preview pane (not hidden, Preview tab
//!   `aria-selected="true"`) and hides the Write pane (Write tab
//!   `aria-selected="false"`). Every pre-existing drawer id/functionality
//!   listed in the assertions below must stay.
//! - CSS: `.drawer` is a wide (>= 800px), centered modal with a
//!   `max-height` bound and internal `overflow-y: auto` scrolling (not
//!   the old `min(460px, 95vw)` right-hand panel); `.drawer-backdrop`
//!   is a fixed full-viewport overlay; a `@media (max-width: 640px)`
//!   rule makes `.drawer` full-width/full-height on small screens.
//! - JS (description): `descriptionEditorMode` defaults to `"preview"`,
//!   `openDrawer` and `openNewCardForm` call
//!   `setDescriptionEditorMode("preview")` (not `"write"`),
//!   `renderDescriptionPreview` still renders via `markdownLite` with
//!   `interactiveChecklist`, Save still reads
//!   `$("drawer-description").value`, and checklist toggles still call
//!   `/checklist/toggle`.
//! - JS (modal a11y): `setCardDrawerBackgroundInert(true|false)` is
//!   called from `openDrawer` / `openNewCardForm` / `closeDrawer` and
//!   sets `inert` + `aria-hidden="true"` on background siblings while
//!   skipping the drawer/backdrop and restoring on close; opening shows
//!   the backdrop and moves focus into the modal (remembering
//!   `document.activeElement`), closing hides the backdrop and
//!   restores focus; `handleCardDrawerKeydown` is registered on
//!   `document` keydown and handles Escape-to-close (only while open)
//!   plus Tab focus cycling; clicking `#card-drawer-backdrop` closes
//!   the drawer.

use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-card-drawer-modal-{}.sqlite",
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

/// Remove every `<template …>…</template>` span (inert cloned content,
/// like in `tests/chat_parity_a11y.rs`).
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

/// Extract a named `function <name>(` body up to the next top-level
/// function / section boundary (pattern from `tests/chat_parity_a11y.rs`).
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

/// Declarations of the first rule whose selector is exactly `selector`
/// (pattern from `tests/ui_polish.rs`).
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

fn nospace(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Width of a CSS rule body in px (first `width:` declaration; `rem`
/// converted at 16px). Returns None when no numeric width is found.
fn rule_width_px(rule: &str) -> Option<f64> {
    for decl in rule.split(';') {
        let Some((prop, value)) = decl.split_once(':') else {
            continue;
        };
        if prop.trim() != "width" {
            continue;
        }
        let value = value.trim();
        if let Some(num) = value.strip_suffix("px").and_then(|n| {
            n.trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.')
                .parse::<f64>()
                .ok()
        }) {
            // `min(920px, 94vw)`: the px arm is what caps the width.
            if let Some(px_at) = value.find("px") {
                let digits: String = value[..px_at]
                    .chars()
                    .rev()
                    .take_while(|c| c.is_ascii_digit() || *c == '.')
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                if let Ok(px) = digits.parse::<f64>() {
                    return Some(px);
                }
            }
            return Some(num);
        }
        if let Some(rem_at) = value.find("rem") {
            let digits: String = value[..rem_at]
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if let Ok(rem) = digits.parse::<f64>() {
                return Some(rem * 16.0);
            }
        }
        return None;
    }
    None
}

// ---------------------------------------------------------------------------
// 1. HTML/modal markup: dialog semantics, backdrop, preview-by-default,
//    and every pre-existing drawer id preserved.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_drawer_is_modal_dialog_with_backdrop_and_preview_default() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;

    // The drawer itself is a modal dialog labelled by its heading.
    let drawer_tag = tag_containing_id(&body, "card-drawer");
    assert!(
        drawer_tag.contains(r#"role="dialog""#),
        "#card-drawer should carry role=\"dialog\" (bigger modal, not a plain side panel); tag was {drawer_tag:?}"
    );
    assert!(
        drawer_tag.contains(r#"aria-modal="true""#),
        "#card-drawer should carry aria-modal=\"true\"; tag was {drawer_tag:?}"
    );
    assert!(
        drawer_tag.contains(r#"aria-labelledby="drawer-heading""#),
        "#card-drawer should carry aria-labelledby=\"drawer-heading\"; tag was {drawer_tag:?}"
    );

    // A backdrop element exists, hidden by default, exactly once in the
    // live DOM (template content excluded).
    assert!(
        body.contains(r#"id="card-drawer-backdrop""#),
        "index.html should contain id=\"card-drawer-backdrop\" (the modal backdrop element)"
    );
    let backdrop_tag = tag_containing_id(&body, "card-drawer-backdrop");
    assert!(
        backdrop_tag.contains("hidden"),
        "#card-drawer-backdrop should be hidden by default; tag was {backdrop_tag:?}"
    );
    let live = strip_template_content(&body);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for id in collect_ids(&live) {
        *counts.entry(id).or_insert(0) += 1;
    }
    for id in ["card-drawer", "card-drawer-backdrop"] {
        assert_eq!(
            counts.get(id).copied().unwrap_or(0),
            1,
            "index.html should contain exactly one live id=\"{id}\" (template content excluded)"
        );
    }
    let duplicates: Vec<String> = counts
        .iter()
        .filter(|(_, count)| **count > 1)
        .map(|(id, count)| format!("id=\"{id}\" x{count}"))
        .collect();
    assert!(
        duplicates.is_empty(),
        "index.html should have NO duplicate live DOM ids (template content excluded); duplicated ids: {duplicates:?}"
    );

    // Initial editor markup shows the parsed preview by default.
    let preview_pane_tag = tag_containing_id(&body, "drawer-description-preview-pane");
    assert!(
        !preview_pane_tag.contains("hidden"),
        "#drawer-description-preview-pane should NOT be hidden initially (parsed Markdown is the default view); tag was {preview_pane_tag:?}"
    );
    let write_pane_tag = tag_containing_id(&body, "drawer-description-write-pane");
    assert!(
        write_pane_tag.contains("hidden"),
        "#drawer-description-write-pane should be hidden initially (raw textarea is behind the Write tab); tag was {write_pane_tag:?}"
    );
    let preview_tab_tag = tag_containing_id(&body, "drawer-description-preview-tab");
    assert!(
        preview_tab_tag.contains(r#"aria-selected="true""#),
        "#drawer-description-preview-tab should start aria-selected=\"true\"; tag was {preview_tab_tag:?}"
    );
    let write_tab_tag = tag_containing_id(&body, "drawer-description-write-tab");
    assert!(
        write_tab_tag.contains(r#"aria-selected="false""#),
        "#drawer-description-write-tab should start aria-selected=\"false\"; tag was {write_tab_tag:?}"
    );

    // All pre-existing drawer ids/functionality stay (comments/
    // attachments, priority/labels/agent/model, landing preview/choice,
    // actions, session/diff, review session jump).
    assert_contains_all(
        &body,
        "GET /",
        &[
            r#"id="drawer-heading""#,
            r#"id="drawer-close-btn""#,
            r#"id="drawer-title""#,
            r#"id="drawer-source-session-banner""#,
            r#"id="drawer-description""#,
            r#"id="drawer-description-preview""#,
            r#"id="drawer-description-write-tab""#,
            r#"id="drawer-description-preview-tab""#,
            r#"id="drawer-checklist-progress""#,
            r#"id="drawer-priority""#,
            r#"id="drawer-labels""#,
            r#"id="drawer-pinned-agent""#,
            r#"id="drawer-pinned-agent-hint""#,
            r#"id="drawer-provider-select""#,
            r#"id="drawer-model-provider""#,
            r#"id="drawer-model-select""#,
            r#"id="drawer-model""#,
            r#"id="drawer-model-variant""#,
            r#"id="drawer-model-preview""#,
            r#"id="drawer-pending-acceptance""#,
            r#"id="drawer-agent-model-info""#,
            r#"id="drawer-agent-info-agent""#,
            r#"id="drawer-agent-info-provider""#,
            r#"id="drawer-agent-info-model""#,
            r#"id="drawer-meta""#,
            r#"id="drawer-session-row""#,
            r#"id="drawer-session-id""#,
            r#"id="drawer-source-session-row""#,
            r#"id="drawer-source-session-id""#,
            r#"id="drawer-agent-row""#,
            r#"id="drawer-agent-id""#,
            r#"id="drawer-provider-row""#,
            r#"id="drawer-agent-provider""#,
            r#"id="drawer-model-row""#,
            r#"id="drawer-agent-model""#,
            r#"id="drawer-attempts-row""#,
            r#"id="drawer-attempts""#,
            r#"id="drawer-error-row""#,
            r#"id="drawer-last-error""#,
            r#"id="drawer-warning-row""#,
            r#"id="drawer-warning""#,
            r#"id="drawer-permission-row""#,
            r#"id="drawer-permission""#,
            r#"id="drawer-landing-row""#,
            r#"id="drawer-landing-text""#,
            r#"id="drawer-landing-preview-row""#,
            r#"id="drawer-landing-preview-text""#,
            r#"id="drawer-review-row""#,
            r#"id="drawer-review-text""#,
            r#"id="drawer-review-session-btn""#,
            r#"id="drawer-landing-choice""#,
            r#"id="drawer-landing-strategy""#,
            r#"id="drawer-landing-test-command""#,
            r#"id="drawer-landing-custom-command""#,
            r#"id="drawer-landing-choice-btn""#,
            r#"id="drawer-landing-cancel-btn""#,
            r#"id="drawer-approve-btn""#,
            r#"id="drawer-request-changes-btn""#,
            r#"id="drawer-retry-btn""#,
            r#"id="drawer-interrupt-btn""#,
            r#"id="drawer-include-comments""#,
            r#"id="drawer-save-btn""#,
            r#"id="drawer-delete-btn""#,
            r#"id="drawer-view-session-btn""#,
            r#"id="drawer-view-diff-btn""#,
            r#"id="drawer-attachments""#,
            r#"id="drawer-attachments-list""#,
            r#"id="drawer-attachment-form""#,
            r#"id="drawer-attachment-file""#,
            r#"id="drawer-attachment-upload-btn""#,
            r#"id="drawer-comments""#,
            r#"id="drawer-comments-list""#,
            r#"id="drawer-comment-form""#,
            r#"id="drawer-comment-body""#,
            r#"id="drawer-comment-add-btn""#,
            r#"id="session-diff""#,
            r#"id="drawer-output""#,
            "Write",
            "Preview",
        ],
    );

    // Primary/danger action styling is preserved on the drawer actions.
    let approve_tag = tag_containing_id(&body, "drawer-approve-btn");
    assert!(
        approve_tag.contains(r#"class="primary""#),
        "#drawer-approve-btn should keep class=\"primary\"; tag was {approve_tag:?}"
    );
    let delete_tag = tag_containing_id(&body, "drawer-delete-btn");
    assert!(
        delete_tag.contains(r#"class="danger""#),
        "#drawer-delete-btn should keep class=\"danger\"; tag was {delete_tag:?}"
    );

    // The session viewer is now a non-modal tab panel/region inside the
    // top #chat-frame, not a second dialog competing with the card drawer.
    let viewer_tag = tag_containing_id(&body, "session-viewer");
    assert!(
        (viewer_tag.contains(r#"role="region""#) || viewer_tag.contains(r#"role="tabpanel""#))
            && !viewer_tag.contains(r#"role="dialog""#)
            && !viewer_tag.contains(r#"aria-modal="true""#),
        "#session-viewer should be a non-modal tab panel/region; tag was {viewer_tag:?}"
    );
    let frame_pos = body
        .find(r#"id="chat-frame""#)
        .expect("#chat-frame should exist");
    let viewer_pos = body
        .find(r#"id="session-viewer""#)
        .expect("#session-viewer should exist");
    assert!(
        frame_pos < viewer_pos,
        "#session-viewer should live inside the top #chat-frame"
    );
}

// ---------------------------------------------------------------------------
// 2. CSS modal: wide centered .drawer, backdrop overlay, small-screen rule.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_drawer_css_is_wide_centered_modal_with_backdrop_and_responsive_rule() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;

    let drawer = css_rule(&css, ".drawer");
    let drawer_ns = nospace(drawer);

    assert!(
        !drawer_ns.contains("min(460px"),
        ".drawer must not keep the old narrow side-panel width min(460px, 95vw); rule was:{drawer}"
    );
    let width_px = rule_width_px(drawer);
    assert!(
        width_px.is_some_and(|px| px >= 800.0),
        ".drawer should be a wide modal with width >= 800px (e.g. min(920px, 94vw)); \
         parsed width was {width_px:?}; rule was:{drawer}"
    );

    let centered = (drawer_ns.contains("left:50%")
        && drawer_ns.contains("top:50%")
        && drawer_ns.contains("translate(-50%"))
        || (drawer_ns.contains("inset:0") && drawer_ns.contains("margin:auto"))
        || (drawer_ns.contains("left:0")
            && drawer_ns.contains("right:0")
            && drawer_ns.contains("margin:auto"));
    assert!(
        centered,
        ".drawer should be centered (left/top 50% + transform: translate(-50%, …), \
         or inset:0 with margin:auto); rule was:{drawer}"
    );

    assert!(
        drawer_ns.contains("position:fixed"),
        ".drawer modal should be position:fixed; rule was:{drawer}"
    );
    assert!(
        drawer_ns.contains("max-height:"),
        ".drawer modal should have a max-height bound (readable height with internal scrolling); rule was:{drawer}"
    );
    assert!(
        drawer_ns.contains("overflow-y:auto"),
        ".drawer modal should scroll internally (overflow-y: auto); rule was:{drawer}"
    );

    // Backdrop: fixed full-viewport overlay behind the modal.
    let backdrop = css_rule(&css, ".drawer-backdrop");
    let backdrop_ns = nospace(backdrop);
    assert!(
        backdrop_ns.contains("position:fixed"),
        ".drawer-backdrop should be position:fixed; rule was:{backdrop}"
    );
    assert!(
        backdrop_ns.contains("inset:0")
            || (backdrop_ns.contains("top:0") && backdrop_ns.contains("left:0")),
        ".drawer-backdrop should cover the viewport (inset: 0 or top/left: 0); rule was:{backdrop}"
    );
    assert!(
        backdrop_ns.contains("background:"),
        ".drawer-backdrop should dim the background (background declaration); rule was:{backdrop}"
    );

    // Responsive: inside some `@media (max-width: 640px)` block, .drawer
    // becomes full-width/full-height.
    let marker = "@media (max-width: 640px)";
    let mut found_responsive_drawer = false;
    let mut search_from = 0;
    while let Some(rel) = css[search_from..].find(marker) {
        let start = search_from + rel + marker.len();
        let segment_end = css[start..]
            .find("@media")
            .map(|offset| start + offset)
            .unwrap_or(css.len());
        let segment = &css[start..segment_end];
        if segment.contains(".drawer") {
            let segment_ns = nospace(segment);
            let full_width =
                segment_ns.contains("width:100vw") || segment_ns.contains("width:100%");
            let full_height = segment_ns.contains("height:100dvh")
                || segment_ns.contains("height:100vh")
                || segment_ns.contains("height:100%")
                || segment_ns.contains("max-height:100dvh")
                || segment_ns.contains("max-height:100vh")
                || segment_ns.contains("max-height:100%");
            if full_width && full_height {
                found_responsive_drawer = true;
            }
        }
        search_from = start;
    }
    assert!(
        found_responsive_drawer,
        "a @media (max-width: 640px) block should make .drawer full-width/full-height on small screens"
    );
}

// ---------------------------------------------------------------------------
// 3. JS default parsed description (+ Save / checklist regressions).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn description_defaults_to_parsed_preview_in_drawer() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;

    assert!(
        js.contains(r#"let descriptionEditorMode = "preview";"#),
        "app.js should default descriptionEditorMode to \"preview\" (parsed Markdown by default), found the declaration with another value"
    );
    assert!(
        !js.contains(r#"let descriptionEditorMode = "write";"#),
        "app.js must not default descriptionEditorMode to \"write\" (raw textarea) anymore"
    );

    let open_body = extract_function_body(&js, "openDrawer");
    assert!(
        open_body.contains(r#"setDescriptionEditorMode("preview")"#),
        "openDrawer should call setDescriptionEditorMode(\"preview\") so the description opens parsed; function body was:\n{open_body}"
    );
    assert!(
        !open_body.contains(r#"setDescriptionEditorMode("write")"#),
        "openDrawer must not force setDescriptionEditorMode(\"write\") on open; function body was:\n{open_body}"
    );

    let new_card_body = extract_function_body(&js, "openNewCardForm");
    assert!(
        new_card_body.contains(r#"setDescriptionEditorMode("preview")"#),
        "openNewCardForm should also open with setDescriptionEditorMode(\"preview\"); function body was:\n{new_card_body}"
    );

    // The preview renderer still parses via markdownLite with clickable
    // checklist items.
    let preview_body = extract_function_body(&js, "renderDescriptionPreview");
    assert!(
        preview_body.contains("markdownLite(") && preview_body.contains("interactiveChecklist: true"),
        "renderDescriptionPreview should render markdownLite(…, {{ interactiveChecklist: true }}); function body was:\n{preview_body}"
    );

    // markdownLite itself still escapes HTML before emitting markup
    // (headings etc.), like tests/checklist.rs pins.
    let lite_start = js
        .find("function markdownLite")
        .expect("markdownLite should be defined in app.js");
    let lite = &js[lite_start..];
    let escaped = lite
        .find("escapeHtml")
        .expect("markdownLite should escape HTML");
    let markup = lite
        .find("<h")
        .expect("markdownLite should emit heading markup");
    assert!(
        escaped < markup,
        "markdownLite should call escapeHtml before emitting markup"
    );

    // Save still reads the raw textarea value (scoped to the save-button
    // listener window), and the Write tab still offers raw editing.
    let save_at = js
        .find(r#"$("drawer-save-btn").addEventListener"#)
        .expect("app.js should wire #drawer-save-btn");
    let save_window = &js[save_at..(save_at + 4000).min(js.len())];
    assert!(
        save_window.contains(r#"description: $("drawer-description").value"#),
        "the drawer Save handler should still save description: $(\"drawer-description\").value; window was:\n{save_window}"
    );
    assert!(
        js.contains(r#"setDescriptionEditorMode("write")"#),
        "the Write tab/listener should still offer the raw editor via setDescriptionEditorMode(\"write\")"
    );

    // Checklist toggles from the preview still persist via the endpoint.
    let toggle_body = extract_function_body(&js, "toggleChecklistItem");
    assert!(
        toggle_body.contains("/checklist/toggle"),
        "toggleChecklistItem should still POST to /checklist/toggle; function body was:\n{toggle_body}"
    );
}

// ---------------------------------------------------------------------------
// 4. JS modal accessibility/focus: inert background, backdrop wiring,
//    Escape/Tab handling, initial + return focus.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_drawer_modal_inert_backdrop_escape_tab_and_focus_wiring() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;

    // Inert helper exists and, scoped to its own body, inerts +
    // aria-hides background siblings (skipping the drawer/backdrop)
    // and restores them.
    let inert_body = extract_function_body(&js, "setCardDrawerBackgroundInert");
    assert!(
        inert_body.contains(".inert = true"),
        "setCardDrawerBackgroundInert should set .inert = true on background elements; function body was:\n{inert_body}"
    );
    assert!(
        inert_body.contains(r#"setAttribute("aria-hidden", "true")"#),
        "setCardDrawerBackgroundInert should set aria-hidden=\"true\" on background elements; function body was:\n{inert_body}"
    );
    assert!(
        inert_body.contains(r#"removeAttribute("aria-hidden")"#),
        "setCardDrawerBackgroundInert should remove aria-hidden when restoring the background; function body was:\n{inert_body}"
    );
    assert!(
        inert_body.contains("\"card-drawer\""),
        "setCardDrawerBackgroundInert should skip the card drawer itself (and its backdrop) when inerting siblings; function body was:\n{inert_body}"
    );

    // Open paths inert the background and show the backdrop.
    let open_body = extract_function_body(&js, "openDrawer");
    assert!(
        open_body.contains("setCardDrawerBackgroundInert(true)"),
        "openDrawer should call setCardDrawerBackgroundInert(true); function body was:\n{open_body}"
    );
    assert!(
        open_body.contains("card-drawer-backdrop") && open_body.contains("hidden = false"),
        "openDrawer should show #card-drawer-backdrop (hidden = false); function body was:\n{open_body}"
    );
    assert!(
        open_body.contains("cardDrawerReturnFocusEl") && open_body.contains("document.activeElement"),
        "openDrawer should remember document.activeElement in cardDrawerReturnFocusEl for return focus; function body was:\n{open_body}"
    );
    assert!(
        open_body.contains(".focus()"),
        "openDrawer should move initial focus into the modal (.focus()); function body was:\n{open_body}"
    );

    let new_card_body = extract_function_body(&js, "openNewCardForm");
    assert!(
        new_card_body.contains("setCardDrawerBackgroundInert(true)"),
        "openNewCardForm (new-card open path) should call setCardDrawerBackgroundInert(true); function body was:\n{new_card_body}"
    );
    assert!(
        new_card_body.contains("card-drawer-backdrop") && new_card_body.contains("hidden = false"),
        "openNewCardForm should show #card-drawer-backdrop (hidden = false); function body was:\n{new_card_body}"
    );

    // Close path restores the background, hides the backdrop, and
    // returns focus.
    let close_body = extract_function_body(&js, "closeDrawer");
    assert!(
        close_body.contains("setCardDrawerBackgroundInert(false)"),
        "closeDrawer should call setCardDrawerBackgroundInert(false) to restore the background; function body was:\n{close_body}"
    );
    assert!(
        close_body.contains("card-drawer-backdrop") && close_body.contains("hidden = true"),
        "closeDrawer should hide #card-drawer-backdrop (hidden = true); function body was:\n{close_body}"
    );
    assert!(
        close_body.contains("cardDrawerReturnFocusEl") && close_body.contains(".focus()"),
        "closeDrawer should restore focus to cardDrawerReturnFocusEl; function body was:\n{close_body}"
    );

    // Backdrop click closes the drawer (some `"card-drawer-backdrop"`
    // reference is followed shortly by a click listener calling
    // closeDrawer).
    let mut backdrop_click_wired = false;
    let mut search_from = 0;
    while let Some(rel) = js[search_from..].find("\"card-drawer-backdrop\"") {
        let at = search_from + rel;
        let window_end = (at + 800).min(js.len());
        let window = &js[at..window_end];
        if window.contains(r#"addEventListener("click""#) && window.contains("closeDrawer") {
            backdrop_click_wired = true;
            break;
        }
        search_from = at + 1;
    }
    assert!(
        backdrop_click_wired,
        "app.js should wire a click listener on #card-drawer-backdrop that closes the drawer"
    );

    // Document keydown handler: registered once, Escape closes only
    // while open, Tab cycles focus inside the drawer.
    assert!(
        js.contains(r#"document.addEventListener("keydown", handleCardDrawerKeydown)"#),
        "app.js should register handleCardDrawerKeydown via document.addEventListener(\"keydown\", handleCardDrawerKeydown)"
    );
    let keydown_body = extract_function_body(&js, "handleCardDrawerKeydown");
    assert!(
        keydown_body.contains("$(\"card-drawer\")") && keydown_body.contains(".hidden"),
        "handleCardDrawerKeydown should only act while the drawer is open (guard on $(\"card-drawer\").hidden); function body was:\n{keydown_body}"
    );
    assert!(
        keydown_body.contains(r#""Escape""#) && keydown_body.contains("closeDrawer()"),
        "handleCardDrawerKeydown should close the drawer on Escape; function body was:\n{keydown_body}"
    );
    assert!(
        keydown_body.contains(r#""Tab""#)
            && keydown_body.contains("shiftKey")
            && keydown_body.contains("querySelectorAll(")
            && keydown_body.contains("first.focus()")
            && keydown_body.contains("last.focus()"),
        "handleCardDrawerKeydown should trap Tab focus cycling (shiftKey, focusable querySelectorAll, first/last .focus()); function body was:\n{keydown_body}"
    );
}

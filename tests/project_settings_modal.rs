//! RED-phase static-contract test for moving project settings out of the
//! sidebar into a modal opened from a cog button next to the active project.
//!
//! Pins only the frontend contract in the static assets (`/`, `/app.js`,
//! `/style.css`), fetched unauthenticated via `oneshot` (the
//! `tests/default_agent_ui.rs` / `tests/landing_ui.rs` / `tests/ui_theme.rs`
//! pattern). No production code is changed by this file; the GREEN phase must
//! make this pass.
//!
//! Requested behaviour (card):
//! 1. A cog/settings button sits next to the active project in the project
//!    header/selector (the board toolbar beside `#board-title`).
//! 2. Clicking it opens the existing project-settings form inside a **modal**
//!    (ticket start, landing, review, "Use defaults", "Save project settings",
//!    status/error feedback) rather than the old inline sidebar section.
//! 3. The modal closes via a close button, a backdrop click and Escape,
//!    restores focus to the cog, traps Tab focus, and exposes `role="dialog"`,
//!    `aria-modal="true"`, a labelled title and labelled icon buttons.
//! 4. The existing project landing settings and first-run landing-setup modal
//!    flows keep working (no regression of `#landing-setup-modal` /
//!    `#workflow-setup-banner` wiring).
//!
//! Implementer-facing contract pinned here (all ids are additive hooks):
//! - `static/index.html`:
//!   - `id="project-settings-cog-btn"` — a `<button>` with an accessible
//!     "settings" label in the board toolbar (after `#board-title`, before
//!     `#workflow-setup-banner`).
//!   - `id="project-settings-modal"` — the modal overlay, containing a child
//!     with `role="dialog"`, `aria-modal="true"` and
//!     `aria-labelledby="project-settings-title"`.
//!   - `id="project-settings-title"`, `id="project-settings-close-btn"`
//!     (labelled "close"), `id="project-settings-backdrop"`.
//!   - the existing `#project-settings-form`, `#project-settings-status`
//!     (`role="status"`) and all ticket-start/landing/review controls, now
//!     nested inside the modal; no inline settings section in the `<aside>`.
//! - `static/app.js`: `openProjectSettingsModal`, `closeProjectSettingsModal`,
//!   `handleProjectSettingsModalKeydown`, and wiring for the cog/close/backdrop
//!   ids, focus restoration, Escape + Tab trap; existing landing-setup and
//!   settings load/save helpers preserved.
//! - `static/style.css`: `.project-settings-modal` / `.project-settings-backdrop`.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-project-settings-modal-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

/// GET without any auth cookie (static assets are public).
async fn get_text(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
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

fn collect_missing(body: &str, uri: &str, needles: &[&str], missing: &mut Vec<String>) {
    for needle in needles {
        if !body.contains(needle) {
            missing.push(format!("{uri} missing {needle:?}"));
        }
    }
}

/// Safe (UTF-8 char-boundary aware) byte window starting at `pos`.
fn window_from(body: &str, pos: usize, after: usize) -> &str {
    let mut end = (pos + after).min(body.len());
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[pos..end]
}

/// True when at least one occurrence of `needle` has a following window that
/// contains every `needles` entry (used for function-body scoped checks where
/// the first occurrence may be a call site rather than the definition).
fn any_forward_window_contains(body: &str, needle: &str, needles: &[&str], after: usize) -> bool {
    for (pos, _) in body.match_indices(needle) {
        let window = window_from(body, pos, after);
        if needles.iter().all(|n| window.contains(n)) {
            return true;
        }
    }
    false
}

/// The smallest HTML tag containing `needle`, if any.
fn tag_containing<'a>(body: &'a str, needle: &str) -> Option<&'a str> {
    let pos = body.find(needle)?;
    let start = body[..pos].rfind('<')?;
    let rel_end = body[pos..].find('>')?;
    Some(&body[start..pos + rel_end + 1])
}

#[tokio::test]
async fn project_settings_modal_ui_contract() {
    let app = test_app().await;
    let html = get_ok_text(app.clone(), "/").await;
    let js = get_ok_text(app.clone(), "/app.js").await;
    let css = get_ok_text(app, "/style.css").await;

    let mut missing: Vec<String> = Vec::new();
    let mut unexpected: Vec<String> = Vec::new();

    // --- (1) cog/settings button next to the active project -----------------
    collect_missing(
        &html,
        "GET /",
        &[r#"id="project-settings-cog-btn""#],
        &mut missing,
    );
    if let Some(tag) = tag_containing(&html, r#"id="project-settings-cog-btn""#) {
        let lower = tag.to_lowercase();
        if !(lower.contains("<button")
            && lower.contains("aria-label")
            && lower.contains("settings"))
        {
            missing.push(format!(
                "GET / cog button must be a <button> with an accessible 'settings' label, got: {tag}"
            ));
        }
    }

    // --- (2) modal structure + existing form, no inline section ------------
    collect_missing(
        &html,
        "GET /",
        &[
            r#"id="project-settings-modal""#,
            r#"id="project-settings-title""#,
            r#"id="project-settings-close-btn""#,
            r#"id="project-settings-backdrop""#,
        ],
        &mut missing,
    );
    if html.contains(r#"id="project-settings-modal""#) {
        let pos = html.find(r#"id="project-settings-modal""#).unwrap();
        let dialog = window_from(&html, pos, 600);
        collect_missing(
            dialog,
            "GET / settings modal dialog",
            &[
                r#"role="dialog""#,
                r#"aria-modal="true""#,
                r#"aria-labelledby="project-settings-title""#,
            ],
            &mut missing,
        );
    }
    if let Some(tag) = tag_containing(&html, r#"id="project-settings-close-btn""#) {
        let lower = tag.to_lowercase();
        if !(lower.contains("<button") && lower.contains("aria-label") && lower.contains("close")) {
            missing.push(format!(
                "GET / modal close button must be a <button> with an accessible 'close' label, got: {tag}"
            ));
        }
    }

    // The existing form and its status feedback must survive the move.
    collect_missing(
        &html,
        "GET /",
        &[
            r#"id="project-settings-form""#,
            r#"id="project-ticket-worktree""#,
            r#"id="project-landing-strategy""#,
            r#"id="project-review-mode""#,
            r#"id="project-settings-defaults-btn""#,
            "Use defaults",
            "Save project settings",
            r#"id="project-settings-status""#,
        ],
        &mut missing,
    );
    if !any_forward_window_contains(
        &html,
        r#"id="project-settings-status""#,
        &[r#"role="status""#],
        160,
    ) {
        missing.push(
            "GET / #project-settings-status must expose role=\"status\" for status/error feedback"
                .into(),
        );
    }

    // Form/status must be nested in the modal, and the old inline sidebar
    // section must not remain in the <aside> (reusing its id *inside* the
    // modal is fine).
    if let (Some(modal), Some(form), Some(status)) = (
        html.find(r#"id="project-settings-modal""#),
        html.find(r#"id="project-settings-form""#),
        html.find(r#"id="project-settings-status""#),
    ) {
        if !(modal < form && form < status) {
            missing.push(format!(
                "GET / settings form/status must live inside #project-settings-modal \
                 (modal={modal}, form={form}, status={status})"
            ));
        }
    }
    if let (Some(section), Some(main)) = (
        html.find(r#"id="project-settings-section""#),
        html.find(r#"<main id="board-area">"#),
    ) {
        if section < main {
            unexpected.push(
                "GET / old inline #project-settings-section still sits in the sidebar <aside> \
                 (it must live inside the modal, not inline)"
                    .into(),
            );
        }
    }

    // Cog sits next to the active project in the header, not buried elsewhere.
    if let (Some(title), Some(cog), Some(banner)) = (
        html.find(r#"id="board-title""#),
        html.find(r#"id="project-settings-cog-btn""#),
        html.find(r#"id="workflow-setup-banner""#),
    ) {
        if !(title < cog && cog < banner) {
            missing.push(format!(
                "GET / cog button must sit next to the active project in the board header \
                 (board-title={title}, cog={cog}, workflow-setup-banner={banner})"
            ));
        }
    }

    // --- (3) modal behaviour in app.js -------------------------------------
    collect_missing(
        &js,
        "GET /app.js",
        &[
            "openProjectSettingsModal",
            "closeProjectSettingsModal",
            "handleProjectSettingsModalKeydown",
            "project-settings-cog-btn",
            "project-settings-close-btn",
            "project-settings-backdrop",
            "project-settings-modal",
            "project-settings-title",
        ],
        &mut missing,
    );
    // Cog click opens the modal.
    if js.contains("project-settings-cog-btn")
        && !any_forward_window_contains(
            &js,
            "project-settings-cog-btn",
            &["addEventListener(\"click\"", "openProjectSettingsModal"],
            300,
        )
    {
        missing
            .push("GET /app.js cog button click must be wired to openProjectSettingsModal".into());
    }
    // Close button and backdrop clicks close the modal.
    if js.contains("project-settings-close-btn")
        && !any_forward_window_contains(
            &js,
            "project-settings-close-btn",
            &["addEventListener(\"click\"", "closeProjectSettingsModal"],
            300,
        )
    {
        missing.push(
            "GET /app.js modal close button click must be wired to closeProjectSettingsModal"
                .into(),
        );
    }
    if js.contains("project-settings-backdrop")
        && !any_forward_window_contains(
            &js,
            "project-settings-backdrop",
            &["addEventListener(\"click\"", "closeProjectSettingsModal"],
            400,
        )
    {
        missing
            .push("GET /app.js backdrop click must be wired to closeProjectSettingsModal".into());
    }
    // Focus is restored to the cog when the modal closes.
    if !any_forward_window_contains(
        &js,
        "closeProjectSettingsModal",
        &["project-settings-cog-btn", ".focus()"],
        1200,
    ) {
        missing.push(
            "GET /app.js closeProjectSettingsModal must restore focus to #project-settings-cog-btn"
                .into(),
        );
    }
    // Escape closes the modal and Tab is trapped inside it (keyboard a11y).
    if !any_forward_window_contains(
        &js,
        "handleProjectSettingsModalKeydown",
        &[
            "Escape",
            "closeProjectSettingsModal",
            "Tab",
            "focusable",
            ".focus()",
        ],
        1400,
    ) {
        missing.push(
            "GET /app.js project settings modal keydown handler must close on Escape and trap Tab \
             focus inside the dialog"
                .into(),
        );
    }
    // Opening the modal moves keyboard focus into it.
    if !any_forward_window_contains(&js, "openProjectSettingsModal", &[".focus()"], 1800) {
        missing.push(
            "GET /app.js openProjectSettingsModal must move focus into the modal for keyboard users"
                .into(),
        );
    }

    // --- (4) merged landing entry point + preserved first-run flows -------
    // The standalone landing settings button/modal is folded into the project
    // settings cog modal (card 74a599f0): its html/js hooks must be gone.
    collect_missing(
        &html,
        "GET /",
        &[
            r#"id="workflow-setup-banner""#,
            r#"id="workflow-setup-configure-btn""#,
        ],
        &mut missing,
    );
    collect_missing(
        &js,
        "GET /app.js",
        &[
            "/landing-setup",
            "/workflow-setup",
            "useWorkflowDefaults",
            "loadProjectSettings",
            "saveProjectSettings",
            "setProjectSettingsStatus",
            "project-settings-defaults-btn",
        ],
        &mut missing,
    );
    // Forbidden: the old standalone landing settings entry point/modal must
    // not linger as duplicate/conflicting controls.
    for needle in [
        r#"id="project-landing-settings-btn""#,
        r#"id="landing-setup-modal""#,
    ] {
        if html.contains(needle) {
            unexpected.push(format!(
                "GET / still contains standalone landing entry {needle:?}"
            ));
        }
    }
    for needle in [
        "project-landing-settings-btn",
        "landing-setup-modal",
        "openLandingSetupModal",
        "landingSetupPayload",
    ] {
        if js.contains(needle) {
            unexpected.push(format!(
                "GET /app.js still contains standalone landing hook {needle:?}"
            ));
        }
    }

    // Every merging/landing control lives exactly once, inside the cog modal.
    let modal_pos = html.find(r#"id="project-settings-modal""#);
    for id in [
        "project-landing-strategy",
        "project-landing-test-commands",
        "project-landing-test-workdir",
        "project-landing-conflict-policy",
        "project-landing-pre-command",
        "project-landing-post-command",
        "project-landing-post-prompt",
        "project-landing-post-session",
        "project-landing-custom-command",
        "project-landing-pr-command",
        "project-landing-dirty-policy",
        "project-landing-require-clean",
        "project-landing-require-ahead",
        "project-landing-send-on-failure",
    ] {
        let needle = format!(r#"id="{id}""#);
        let occurrences = html.matches(&needle).count();
        if occurrences != 1 {
            missing.push(format!(
                "GET / {needle:?} must appear exactly once, found {occurrences}"
            ));
        }
        if let (Some(modal), Some(pos)) = (modal_pos, html.find(&needle)) {
            if pos < modal {
                missing.push(format!(
                    "GET / {needle:?} must sit inside #project-settings-modal \
                     (modal={modal}, control={pos})"
                ));
            }
        }
    }

    // First approval routes into the project settings modal, not a standalone
    // landing-setup modal: the note lives inside the cog modal and the Approve
    // handler offers both the workflow route and openProjectSettingsModal.
    collect_missing(
        &html,
        "GET /",
        &[r#"id="project-settings-first-approval-note""#],
        &mut missing,
    );
    if let (Some(modal), Some(note)) = (
        html.find(r#"id="project-settings-modal""#),
        html.find(r#"id="project-settings-first-approval-note""#),
    ) {
        if note < modal {
            missing.push(format!(
                "GET / #project-settings-first-approval-note must live inside \
                 #project-settings-modal (modal={modal}, note={note})"
            ));
        }
    }
    if !any_forward_window_contains(
        &js,
        "drawer-approve-btn",
        &["/landing-setup", "openProjectSettingsModal"],
        1600,
    ) {
        missing.push(
            "GET /app.js first approval must route through #project-settings-modal \
             (a forward window from 'drawer-approve-btn' must contain both \
             '/landing-setup' and 'openProjectSettingsModal')"
                .into(),
        );
    }

    // --- (5) first-approval setup works in the All-projects view ------------
    // Regression (card 74a599f0, round 1): in the All-projects board view,
    // approving a card that needs first-approval setup dead-ended because the
    // approve handler called openProjectSettingsModal('approve', cardId), but
    // that function bailed out with "Select a project first." (it guarded on
    // !currentProjectId || isAllProjectsView), and saveProjectSettings also
    // bailed out there (otherwise writing settings to currentProjectId). The
    // removed openLandingSetupModal used activeLandingProjectId() (the card's
    // own project), so this flow used to work. The settings modal must capture
    // that project id for approve mode and use it for both load and save, and
    // must clear it when the modal closes.

    // (a) a captured save target for approve mode exists in app.js.
    collect_missing(
        &js,
        "GET /app.js",
        &["projectSettingsApprovalProjectId"],
        &mut missing,
    );

    // (b) openProjectSettingsModal resolves the card's project via
    // activeLandingProjectId(), is aware of isAllProjectsView, and force-loads
    // that project's settings so a subsequent save does not clobber other
    // sections (ticket-start/review).
    if !any_forward_window_contains(
        &js,
        "function openProjectSettingsModal",
        &[
            "activeLandingProjectId",
            "loadProjectSettings(",
            "isAllProjectsView",
        ],
        1800,
    ) {
        missing.push(
            "GET /app.js openProjectSettingsModal must resolve the card's project via \
             activeLandingProjectId(), handle isAllProjectsView, and loadProjectSettings(...) \
             for that project (forward window from 'function openProjectSettingsModal', \
             1800 chars, must contain all three)"
                .into(),
        );
    }

    // (c) the old unconditional All-projects guard must be gone from the
    // openProjectSettingsModal body (approve mode has a valid card project).
    if let Some(pos) = js.find("function openProjectSettingsModal") {
        let open_window = window_from(&js, pos, 1800);
        if open_window.contains("if (!currentProjectId || isAllProjectsView)") {
            unexpected.push(
                "GET /app.js openProjectSettingsModal still contains the old unconditional \
                 guard 'if (!currentProjectId || isAllProjectsView)' — it dead-ends first-approval \
                 in the All-projects view"
                    .into(),
            );
        }
    }

    // (d) saveProjectSettings writes to the captured approval project id.
    if !any_forward_window_contains(
        &js,
        "function saveProjectSettings",
        &["projectSettingsApprovalProjectId"],
        1200,
    ) {
        missing.push(
            "GET /app.js saveProjectSettings must use projectSettingsApprovalProjectId \
             (forward window from 'function saveProjectSettings', 1200 chars)"
                .into(),
        );
    }

    // (e) closeProjectSettingsModal clears the captured approval project id.
    if !any_forward_window_contains(
        &js,
        "function closeProjectSettingsModal",
        &["projectSettingsApprovalProjectId"],
        600,
    ) {
        missing.push(
            "GET /app.js closeProjectSettingsModal must clear projectSettingsApprovalProjectId \
             (forward window from 'function closeProjectSettingsModal', 600 chars)"
                .into(),
        );
    }

    // (f) loadProjectSettings accepts a `force` flag so the approve path can
    // load the card's project settings even in the All-projects view (otherwise
    // saving would clobber the ticket-start/review sections).
    if !any_forward_window_contains(&js, "function loadProjectSettings", &["force"], 900) {
        missing.push(
            "GET /app.js loadProjectSettings must accept a `force` flag so the approve path \
             can load the card's project settings in the All-projects view \
             (forward window from 'function loadProjectSettings', 900 chars)"
                .into(),
        );
    }

    // --- styling hooks for the modal + backdrop ----------------------------
    collect_missing(
        &css,
        "GET /style.css",
        &[".project-settings-modal", ".project-settings-backdrop"],
        &mut missing,
    );

    let problems: Vec<String> = missing
        .iter()
        .map(|m| format!("MISSING {m}"))
        .chain(unexpected.iter().map(|u| format!("UNEXPECTED {u}")))
        .collect();
    assert!(
        problems.is_empty(),
        "project-settings modal UI contract has {} problem(s):\n  {}\n\
         (GET / is {} chars, GET /app.js is {} chars, GET /style.css is {} chars)",
        problems.len(),
        problems.join("\n  "),
        html.chars().count(),
        js.chars().count(),
        css.chars().count()
    );
}

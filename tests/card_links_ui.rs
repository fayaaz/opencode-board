//! RED-phase tests for the card-links Web UI.
//!
//! Backend/CLI/plugin card links already exist (see `tests/card_links.rs`):
//! card JSON carries an additive `links` array whose entries carry
//! `id, relation, direction ("outgoing"|"incoming"), card_id` (the OTHER
//! card), `ticket_key, title, list_kind, list_name, status, missing`, and
//! `GET/POST /api/cards/{id}/links` (`POST` body `{relation, target}`) plus
//! `DELETE /api/cards/{id}/links/{link_id}` manage them. This file pins only
//! the missing frontend contract in the embedded static assets (`/`,
//! `/app.js`, `/style.css`), fetched unauthenticated via the
//! `Config::for_test` + `build_app` + `oneshot` harness
//! (`tests/card_drawer_modal.rs`, `tests/comments_ui.rs`, `tests/landing_ui.rs`).
//!
//! Implementer-facing contract pinned here (one test collects every missing
//! piece so the RED failure lists them all):
//!
//! - HTML (`static/index.html`): inside `#card-drawer`, a links section
//!   `#drawer-links` containing `#drawer-links-list`, an add form
//!   `#drawer-link-form` with a text input `#drawer-link-target` (hint text
//!   mentioning a ticket key — it accepts a ticket key OR a card id), a text
//!   input `#drawer-link-relation` holding arbitrary non-empty relation text
//!   (a datalist of suggestions is optional and not pinned), a submit button
//!   `#drawer-link-add-btn` ("Add link"), and an in-drawer feedback element
//!   `#drawer-link-error`. Each id appears exactly once.
//! - CSS (`static/style.css`): rules for `.drawer-links`,
//!   `.drawer-links-list`, `.drawer-link-item`, `.drawer-link-open`,
//!   `.drawer-link-remove`, `.drawer-link-missing` and the board-face
//!   `.card-links-badge`.
//! - JS pure helpers (`static/app.js`), delimited by
//!   `// BEGIN card-links` … `// END card-links` (extracted and executed
//!   with `node`, falling back to `gjs`, like `tests/quick_view_pure.rs`):
//!   - `cardLinksOf(card)` — `card.links` when it is an array, else `[]`
//!     (null card / missing / non-array `links` never throw);
//!   - `cardLinkBadgeText(card)` — `""` when there are no links, else
//!     `"🔗 N"`;
//!   - `cardLinkStatusText(link)` — `"missing"` for `missing: true`, else
//!     `status || list_kind || ""` (never throws on null);
//!   - `renderCardLinks(card, links)` — builds one `.drawer-link-item` per
//!     link as real DOM nodes with click handlers (the
//!     attachments/comments pattern; text via `textContent` or `escapeHtml`
//!     fragments inside those nodes) showing the
//!     relation, the direction (`outgoing`/`incoming`), the other card's
//!     ticket key + title and its current status/list, with an open control
//!     (`.drawer-link-open`) that resolves the other card via
//!     `findCardById(link.card_id …)` and calls `openDrawer`, and a remove
//!     control (`.drawer-link-remove`) issuing
//!     `DELETE /api/cards/{card.id}/links/{link.id}` before refreshing.
//!     `missing: true` links render a visible missing/unknown label and are
//!     NOT openable. All link text (relation, ticket key, title, status,
//!     direction) is escaped (`escapeHtml`) or assigned via `textContent` —
//!     never interpolated raw into `innerHTML` (AGENTS.md §3).
//!   - `loadCardLinks(card)` — `GET /api/cards/{card.id}/links`, then
//!     `renderCardLinks`, surfacing failures in the drawer.
//! - JS wiring: `openDrawer` calls `loadCardLinks(card)` (like
//!   `loadComments`/`loadAttachments`); `openNewCardForm` hides
//!   `#drawer-links` (`hidden = true`, no card id yet); `renderCard` adds a
//!   `.card-links-badge` using `cardLinkBadgeText(card)` only when non-empty
//!   (absent at 0 links); the `#drawer-link-form` submit handler trims both
//!   inputs, POSTs `{relation, target}` to `/api/cards/{id}/links`, surfaces
//!   validation/server errors in `#drawer-link-error` (or `setMessage`),
//!   then refreshes with `loadCardLinks(` and `loadBoard(`.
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

const BEGIN_MARKER: &str = "// BEGIN card-links";
const END_MARKER: &str = "// END card-links";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-card-links-ui-{}.sqlite",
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
/// function / section boundary (pattern from
/// `tests/card_drawer_modal.rs`), without panicking when absent.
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

/// Declarations of the first rule whose selector list contains exactly
/// `selector` (pattern from `tests/card_drawer_modal.rs`), or None.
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

fn extract_card_links_block_opt(source: &str) -> Option<String> {
    let begin = source.find(BEGIN_MARKER)?;
    let body_start = begin + BEGIN_MARKER.len();
    let rel = source[body_start..].find(END_MARKER)?;
    Some(source[body_start..body_start + rel].to_string())
}

/// A char-boundary-safe slice `[start..end]` window of `text`.
fn window_slice(text: &str, start: usize, end: usize) -> &str {
    let mut start = start.min(text.len());
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = end.min(text.len());
    while end > start && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[start..end]
}

/// The window following the `#drawer-link-form` submit-listener
/// registration, if the form is wired at all.
fn link_form_handler_window(js: &str) -> Option<String> {
    let mut from = 0;
    while let Some(rel) = js[from..].find("drawer-link-form") {
        let at = from + rel;
        let window = window_slice(js, at, at + 4000);
        if window.contains(r#"addEventListener("submit""#)
            || window.contains("addEventListener('submit'")
        {
            return Some(window.to_string());
        }
        from = at + 1;
    }
    None
}

/// True when some `/links/…` URL construction (template `${…}`, string
/// concatenation or `encodeURIComponent`) sits next to a `DELETE`.
fn has_delete_link_call(js: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = js[from..].find("/links/") {
        let at = from + rel;
        let after = window_slice(js, at, at + 200);
        if after.contains("${") || after.contains("encodeURIComponent") || after.contains('+')
        {
            let window = window_slice(js, at.saturating_sub(200), at + 600);
            if window.contains("DELETE") {
                return true;
            }
        }
        from = at + 1;
    }
    false
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_card_links_ui_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

/// Run the extracted card-links block under a stub DOM/fetch with `node`
/// (falling back to `gjs`). Returns `Some(failure)` on a harness failure,
/// `None` on success or when neither runtime exists (repo convention).
fn run_card_links_harness(block: &str, render_extra: &str) -> Option<String> {
    let harness = format!("{HARNESS_PREAMBLE}\n{block}\n{render_extra}\n{HARNESS_JS}\n");
    let harness_path = unique_harness_path();
    if let Err(e) = std::fs::write(&harness_path, &harness) {
        return Some(format!(
            "failed to write card-links harness {}: {e}",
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
                    "skipping card-links JS harness: neither `node` nor `gjs` found in PATH"
                );
                let _ = std::fs::remove_file(&harness_path);
                return None;
            }
            Err(e) => {
                return Some(format!("failed to spawn `gjs` for the card-links harness: {e}"));
            }
        },
        Err(e) => {
            return Some(format!(
                "failed to spawn `node` for the card-links harness: {e}"
            ));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() || !stdout.contains("CARD_LINKS_UI_OK") {
        // Keep the harness file for inspection, like the
        // tests/quick_view_pure.rs panic path.
        return Some(format!(
            "card-links JS harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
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
async fn card_links_drawer_ui_contract() {
    let mut failures: Vec<String> = Vec::new();
    let app = test_app().await;

    // ------------------------------------------------------------------
    // 1. HTML: links section + add form inside the card drawer.
    // ------------------------------------------------------------------
    let html = get_ok_text(app.clone(), "/").await;
    let ids = [
        "drawer-links",
        "drawer-links-list",
        "drawer-link-form",
        "drawer-link-target",
        "drawer-link-relation",
        "drawer-link-add-btn",
        "drawer-link-error",
    ];
    for id in ids {
        let needle = format!("id=\"{id}\"");
        let count = html.matches(&needle).count();
        if count != 1 {
            failures.push(format!(
                "index.html should contain exactly one {needle} for the card-links drawer UI, found {count}"
            ));
        }
    }
    for needle in ["<h3>Links</h3>", "Add link"] {
        if !html.contains(needle) {
            failures.push(format!(
                "index.html should contain {needle:?} in the drawer links section"
            ));
        }
    }
    // The section lives inside the (first) drawer aside.
    let inside_drawer = match (
        html.find("id=\"card-drawer\"").and_then(|start| {
            html[start..]
                .find("</aside>")
                .map(|rel| (start, start + rel))
        }),
        html.find("id=\"drawer-links\""),
    ) {
        (Some((drawer_start, drawer_end)), Some(links_pos)) => {
            links_pos > drawer_start && links_pos < drawer_end
        }
        _ => false,
    };
    if !inside_drawer {
        failures.push(
            "index.html: #drawer-links should be inside the #card-drawer aside".to_string(),
        );
    }
    // Target: free-text input hinting a ticket key (or card id accepted).
    match find_tag_containing_id(&html, "drawer-link-target") {
        Some(tag) => {
            if !tag.contains(r#"type="text""#) {
                failures.push(format!(
                    "#drawer-link-target should be a text input; tag was {tag:?}"
                ));
            }
            if !tag.to_lowercase().contains("ticket") {
                failures.push(format!(
                    "#drawer-link-target should hint that a ticket key (or card id) is accepted (placeholder/label mentioning \"ticket\"); tag was {tag:?}"
                ));
            }
        }
        None => failures.push("#drawer-link-target tag missing (see id count above)".to_string()),
    }
    // Relation: arbitrary non-empty text, so a text input (not only a select).
    match find_tag_containing_id(&html, "drawer-link-relation") {
        Some(tag) => {
            if !tag.contains(r#"type="text""#) {
                failures.push(format!(
                    "#drawer-link-relation should be a text input accepting arbitrary relation text; tag was {tag:?}"
                ));
            }
        }
        None => {
            failures.push("#drawer-link-relation tag missing (see id count above)".to_string())
        }
    }
    match find_tag_containing_id(&html, "drawer-link-add-btn") {
        Some(tag) => {
            if !tag.contains(r#"type="submit""#) {
                failures.push(format!(
                    "#drawer-link-add-btn should be type=\"submit\"; tag was {tag:?}"
                ));
            }
        }
        None => {
            failures.push("#drawer-link-add-btn tag missing (see id count above)".to_string())
        }
    }

    // ------------------------------------------------------------------
    // 2. CSS: drawer links + board badge rules (exact selectors).
    // ------------------------------------------------------------------
    let css = get_ok_text(app.clone(), "/style.css").await;
    for selector in [
        ".drawer-links",
        ".drawer-links-list",
        ".drawer-link-item",
        ".drawer-link-open",
        ".drawer-link-remove",
        ".drawer-link-missing",
        ".card-links-badge",
    ] {
        if css_rule_exact_opt(&css, selector).is_none() {
            failures.push(format!(
                "style.css should contain a CSS rule for selector {selector}"
            ));
        }
    }

    // ------------------------------------------------------------------
    // 3. JS: pure-block markers/functions, endpoint wiring, drawer open
    //    paths, board badge, add-form handler, delete handler.
    // ------------------------------------------------------------------
    let js = get_ok_text(app, "/app.js").await;
    let global_needles = [
        BEGIN_MARKER,
        END_MARKER,
        "function renderCardLinks(",
        "function loadCardLinks(",
        "function cardLinksOf(",
        "function cardLinkBadgeText(",
        "function cardLinkStatusText(",
    ];
    let missing = missing_needles(&js, &global_needles);
    if !missing.is_empty() {
        failures.push(format!(
            "app.js should contain the card-links helpers {global_needles:?}; missing: {missing:?}"
        ));
    }

    match extract_function_body_opt(&js, "openDrawer") {
        Some(body) => {
            if !body.contains("loadCardLinks(card)") {
                failures.push(
                    "openDrawer should call loadCardLinks(card) so the drawer links load on open (like loadComments/loadAttachments)"
                        .to_string(),
                );
            }
        }
        None => failures.push("app.js should define openDrawer".to_string()),
    }
    match extract_function_body_opt(&js, "openNewCardForm") {
        Some(body) => {
            if !(body.contains("\"drawer-links\"") && body.contains("hidden = true")) {
                failures.push(
                    "openNewCardForm should hide #drawer-links (hidden = true) for a not-yet-saved card"
                        .to_string(),
                );
            }
        }
        None => failures.push("app.js should define openNewCardForm".to_string()),
    }
    match extract_function_body_opt(&js, "renderCard") {
        Some(body) => {
            if !body.contains("card-links-badge") {
                failures.push(
                    "renderCard should add a .card-links-badge board-face badge when a card has links"
                        .to_string(),
                );
            }
            if !body.contains("cardLinkBadgeText(card)") {
                failures.push(
                    "renderCard should derive the badge via cardLinkBadgeText(card) (empty/absent at 0 links)"
                        .to_string(),
                );
            }
        }
        None => failures.push("app.js should define renderCard".to_string()),
    }
    match extract_function_body_opt(&js, "loadCardLinks") {
        Some(body) => {
            for needle in ["fetchJson(", "/links", "renderCardLinks("] {
                if !body.contains(needle) {
                    failures.push(format!(
                        "loadCardLinks should GET the card links endpoint via fetchJson, render them, and handle errors; missing {needle:?} in its body"
                    ));
                }
            }
            if !(body.contains("drawer-link-error") || body.contains("setMessage(")) {
                failures.push(
                    "loadCardLinks should surface load failures in the drawer (#drawer-link-error or setMessage)"
                        .to_string(),
                );
            }
        }
        None => failures.push("app.js should define loadCardLinks (see global needles)".to_string()),
    }

    match link_form_handler_window(&js) {
        Some(window) => {
            for needle in [
                "/links",
                r#"jsonOptions("POST""#,
                "relation:",
                "target:",
                ".trim()",
                "loadCardLinks(",
                "loadBoard(",
            ] {
                if !window.contains(needle) {
                    failures.push(format!(
                        "the #drawer-link-form submit handler should trim target/relation, POST {{relation, target}} to /api/cards/{{id}}/links and refresh (loadCardLinks + loadBoard); missing {needle:?} in the handler window"
                    ));
                }
            }
            if !(window.contains("drawer-link-error") || window.contains("setMessage(")) {
                failures.push(
                    "the #drawer-link-form submit handler should surface validation/server errors in the drawer (#drawer-link-error or setMessage)"
                        .to_string(),
                );
            }
            if !(window.contains("drawer-link-target") && window.contains("drawer-link-relation")) {
                failures.push(
                    "the #drawer-link-form submit handler should read #drawer-link-target and #drawer-link-relation"
                        .to_string(),
                );
            }
        }
        None => failures.push(
            "app.js should wire a submit listener on #drawer-link-form".to_string(),
        ),
    }

    if !has_delete_link_call(&js) {
        failures.push(
            "app.js should DELETE /api/cards/{id}/links/{link_id} from a link remove control"
                .to_string(),
        );
    }

    // ------------------------------------------------------------------
    // 4. Behavioural harness over the BEGIN/END card-links block:
    //    pure helpers + renderCardLinks under a stub DOM (normal,
    //    incoming, missing and XSS-payload links; open/remove clicks;
    //    empty/missing `links` arrays).
    // ------------------------------------------------------------------
    match extract_card_links_block_opt(&js) {
        Some(block) => {
            // renderCardLinks may live just outside the markers; append
            // its definition when the block does not already contain it.
            let render_extra = if block.contains("function renderCardLinks(") {
                String::new()
            } else {
                extract_function_body_opt(&js, "renderCardLinks").unwrap_or_default()
            };
            if let Some(failure) = run_card_links_harness(&block, &render_extra) {
                failures.push(failure);
            }
        }
        None => failures.push(format!(
            "app.js is missing the `{BEGIN_MARKER}` … `{END_MARKER}` block holding cardLinksOf/cardLinkBadgeText/cardLinkStatusText/renderCardLinks/loadCardLinks (JS harness skipped)"
        )),
    }

    assert!(
        failures.is_empty(),
        "card-links UI contract failures ({}):\n- {}",
        failures.len(),
        failures.join("\n- ")
    );
}

/// Stub globals the extracted card-links block may touch. Kept free of the
/// real `$`/DOM so the block runs under plain node/gjs; `escapeHtml` is the
/// real app.js implementation copied verbatim.
const HARNESS_PREAMBLE: &str = r#"
var __els = {};
var __opened = [];
var __fetches = [];
var __messages = [];
var __boardLoads = 0;
var currentCard = { id: "card-a" };
var currentProjectId = "proj-1";
function $(id) {
  if (!__els[id]) __els[id] = new StubElement("div");
  return __els[id];
}
function escapeHtml(value) {
  return String(value == null ? "" : value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}
function setMessage(text) { __messages.push(String(text || "")); }
function findCardById(id) {
  if (id == null || String(id) === "") return null;
  return { id: String(id), ticket_key: "ALPHA-2", title: "Linked target", project_id: "proj-1" };
}
function openDrawer(card) { __opened.push(card); }
function loadBoard() { __boardLoads += 1; return Promise.resolve(); }
function fetchJson(url, options) {
  var opts = options || {};
  __fetches.push({ url: String(url), options: opts });
  var method = opts.method || "GET";
  if (method === "DELETE") return Promise.resolve({ deleted: true, links: [] });
  if (String(url).indexOf("/links") !== -1) return Promise.resolve({ card_id: "card-a", links: [] });
  return Promise.resolve({ id: "card-b", ticket_key: "ALPHA-2", title: "Linked target" });
}
function confirm() { return true; }
function StubElement(tag) {
  this.tagName = String(tag || "div").toUpperCase();
  this.children = [];
  this.childNodes = this.children;
  this.className = "";
  this._text = "";
  this._html = "";
  this.attrs = {};
  this.dataset = {};
  this.listeners = {};
  this.style = {};
  this.value = "";
  this.hidden = false;
  this.disabled = false;
  this.onclick = null;
  var self = this;
  this.classList = {
    add: function (c) {
      var parts = self.className ? self.className.split(/\s+/) : [];
      if (parts.indexOf(c) === -1) parts.push(c);
      self.className = parts.filter(Boolean).join(" ");
    },
    remove: function (c) {
      self.className = self.className.split(/\s+/).filter(function (p) { return p && p !== c; }).join(" ");
    },
    contains: function (c) { return self.className.split(/\s+/).indexOf(c) !== -1; }
  };
}
StubElement.prototype.appendChild = function (child) {
  child.parentNode = this;
  this.children.push(child);
  return child;
};
StubElement.prototype.append = function () {
  for (var i = 0; i < arguments.length; i++) this.appendChild(arguments[i]);
};
StubElement.prototype.insertBefore = function (child, ref) {
  child.parentNode = this;
  var at = this.children.indexOf(ref);
  if (at === -1) this.children.push(child); else this.children.splice(at, 0, child);
  return child;
};
StubElement.prototype.removeChild = function (child) {
  this.children = this.children.filter(function (c) { return c !== child; });
  this.childNodes = this.children;
  return child;
};
StubElement.prototype.replaceChildren = function () {
  this.children = [];
  this.childNodes = this.children;
  for (var i = 0; i < arguments.length; i++) this.appendChild(arguments[i]);
};
StubElement.prototype.setAttribute = function (name, value) {
  this.attrs[name] = String(value);
  if (name === "class") this.className = String(value);
  if (name === "id") this.id = String(value);
};
StubElement.prototype.getAttribute = function (name) {
  return Object.prototype.hasOwnProperty.call(this.attrs, name) ? this.attrs[name] : null;
};
StubElement.prototype.addEventListener = function (type, fn) {
  if (!this.listeners[type]) this.listeners[type] = [];
  this.listeners[type].push(fn);
};
StubElement.prototype.focus = function () {};
Object.defineProperty(StubElement.prototype, "textContent", {
  get: function () {
    var t = this._text;
    for (var i = 0; i < this.children.length; i++) t += this.children[i].textContent;
    return t;
  },
  set: function (v) {
    this._text = v == null ? "" : String(v);
    this.children = [];
    this.childNodes = this.children;
    this._html = "";
  }
});
Object.defineProperty(StubElement.prototype, "innerHTML", {
  get: function () {
    var h = this._html;
    for (var i = 0; i < this.children.length; i++) h += "\n" + this.children[i].innerHTML;
    return h;
  },
  set: function (v) {
    this._html = v == null ? "" : String(v);
    this.children = [];
    this.childNodes = this.children;
    this._text = "";
  }
});
var document = {
  createElement: function (tag) { return new StubElement(tag); },
  createTextNode: function (text) {
    var el = new StubElement('#text');
    el._text = String(text == null ? "" : text);
    return el;
  },
  getElementById: function (id) { return $(id); },
  body: new StubElement("body")
};
"#;

/// Assertions appended after the extracted block: pure-helper behaviour,
/// then renderCardLinks over outgoing/incoming/missing/XSS fixtures.
const HARNESS_JS: &str = r#"
(function () {
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }
  function assertContains(haystack, needle, label) {
    if (String(haystack).indexOf(needle) === -1) {
      throw new Error(label + " expected to contain " + JSON.stringify(needle) + " in " + JSON.stringify(String(haystack)).slice(0, 600));
    }
  }
  assertTrue(typeof cardLinksOf === "function", "cardLinksOf defined");
  assertTrue(typeof cardLinkBadgeText === "function", "cardLinkBadgeText defined");
  assertTrue(typeof cardLinkStatusText === "function", "cardLinkStatusText defined");
  assertTrue(typeof renderCardLinks === "function", "renderCardLinks defined");

  // --- cardLinksOf: missing/non-array links are empty, never throw -----
  assertEq(cardLinksOf(null), [], "cardLinksOf(null)");
  assertEq(cardLinksOf({}), [], "cardLinksOf({})");
  assertEq(cardLinksOf({ links: undefined }), [], "cardLinksOf links undefined");
  assertEq(cardLinksOf({ links: null }), [], "cardLinksOf links null");
  assertEq(cardLinksOf({ links: "nope" }), [], "cardLinksOf links non-array");
  assertEq(cardLinksOf({ links: [{ id: "l1" }] }).length, 1, "cardLinksOf keeps array");

  // --- cardLinkBadgeText: hidden/absent at 0, compact count above ------
  assertEq(cardLinkBadgeText(null), "", "badge on null card");
  assertEq(cardLinkBadgeText({}), "", "badge with no links field");
  assertEq(cardLinkBadgeText({ links: [] }), "", "badge with zero links");
  assertEq(cardLinkBadgeText({ links: undefined }), "", "badge with undefined links");
  assertEq(cardLinkBadgeText({ links: [{ id: "l1" }, { id: "l2" }] }), "🔗 2", "badge counts links");

  // --- cardLinkStatusText: status first, missing labelled --------------
  assertEq(cardLinkStatusText({ missing: true, status: "done", list_kind: "done" }), "missing", "missing status text");
  assertEq(cardLinkStatusText({ status: "in_progress", list_kind: "in_progress", list_name: "In Progress" }), "in_progress", "status text prefers status");
  assertEq(cardLinkStatusText({ list_kind: "review" }), "review", "status text falls back to list_kind");
  assertEq(cardLinkStatusText({}), "", "status text on empty link");
  assertEq(cardLinkStatusText(null), "", "status text on null link");

  // --- renderCardLinks over a stub DOM ---------------------------------
  function collect(el, out) {
    out.push(el);
    for (var i = 0; i < el.children.length; i++) collect(el.children[i], out);
    return out;
  }
  function allHtml(el) {
    var h = el._html || "";
    for (var i = 0; i < el.children.length; i++) h += "\n" + allHtml(el.children[i]);
    return h;
  }
  function combined(el) { return el.textContent + "\n" + allHtml(el); }
  function isRemoveEl(el) {
    var cls = String(el.className || "");
    var txt = String(el.textContent || "").trim();
    return cls.indexOf("drawer-link-remove") !== -1 || cls.indexOf("remove") !== -1 ||
      cls.indexOf("unlink") !== -1 || txt === "Remove" || txt === "Unlink";
  }
  function clickables(root) {
    return collect(root, []).filter(function (el) {
      return (el.listeners && el.listeners.click && el.listeners.click.length) ||
        typeof el.onclick === "function";
    });
  }
  function fireClick(el) {
    var ev = { preventDefault: function () {}, stopPropagation: function () {} };
    var fns = [];
    if (el.listeners && el.listeners.click) fns = fns.concat(el.listeners.click);
    if (typeof el.onclick === "function") fns.push(el.onclick);
    for (var i = 0; i < fns.length; i++) fns[i](ev);
  }

  var links = [
    {
      id: "link-1", project_id: "proj-1", source_card_id: "card-a", target_card_id: "card-b",
      relation: "blocks <script>alert(1)</script>", direction: "outgoing",
      card_id: "card-b", ticket_key: "ALPHA-2",
      title: "<img src=x onerror=alert(2)>Target card",
      list_kind: "in_progress", list_name: "In Progress", status: "in_progress", missing: false
    },
    {
      id: "link-2", project_id: "proj-1", source_card_id: "card-c", target_card_id: "card-a",
      relation: "depends on", direction: "incoming",
      card_id: "card-c", ticket_key: "ALPHA-3", title: "Third card",
      list_kind: "done", list_name: "Done", status: "done", missing: false
    },
    {
      id: "link-3", project_id: "proj-1", source_card_id: "card-a", target_card_id: "deleted-1",
      relation: "related to", direction: "outgoing",
      card_id: "deleted-1", ticket_key: null, title: null,
      list_kind: null, list_name: null, status: null, missing: true
    }
  ];
  var cardA = { id: "card-a", links: links };
  __opened = [];
  __fetches = [];
  renderCardLinks(cardA, links);
  var list = $("drawer-links-list");
  var text = combined(list);
  var lower = text.toLowerCase();
  var html = allHtml(list);

  assertContains(text, "ALPHA-2", "rendered other-card ticket key");
  assertContains(text, "ALPHA-3", "rendered incoming ticket key");
  assertContains(text, "Target", "rendered other-card title");
  assertContains(text, "Third card", "rendered incoming title");
  assertContains(lower, "blocks", "rendered relation label");
  assertContains(lower, "outgoing", "rendered outgoing direction");
  assertContains(lower, "incoming", "rendered incoming direction");
  assertTrue(
    lower.indexOf("in_progress") !== -1 || lower.indexOf("in progress") !== -1,
    "rendered current status/list for the in-progress link"
  );
  assertContains(lower, "done", "rendered current status/list for the done link");
  assertTrue(
    lower.indexOf("missing") !== -1 || lower.indexOf("unknown") !== -1,
    "missing linked card is labelled missing/unknown"
  );

  // XSS: payloads must never land as raw HTML, only as text/escaped HTML.
  assertTrue(html.indexOf("<script>alert(1)</script>") === -1, "relation payload not injected as raw HTML: " + html.slice(0, 400));
  assertTrue(html.indexOf("<img src=x onerror") === -1, "title payload not injected as raw HTML: " + html.slice(0, 400));
  assertTrue(
    text.indexOf("<script>alert(1)</script>") !== -1 || html.indexOf("&lt;script&gt;") !== -1,
    "relation payload shown as text or escaped HTML"
  );
  assertTrue(
    text.indexOf("<img src=x onerror=alert(2)>") !== -1 || html.indexOf("&lt;img") !== -1,
    "title payload shown as text or escaped HTML"
  );

  // Open controls call the existing drawer open path for the OTHER card.
  var els = clickables(list);
  for (var i = 0; i < els.length; i++) {
    if (!isRemoveEl(els[i])) fireClick(els[i]);
  }
  var openedIds = __opened.map(function (c) { return c && c.id; });
  assertContains(openedIds.join(","), "card-b", "open control opens the outgoing linked card");
  assertContains(openedIds.join(","), "card-c", "open control opens the incoming linked card via card_id (other card)");
  assertTrue(openedIds.indexOf("deleted-1") === -1, "missing linked card is not openable, opened: " + openedIds.join(","));

  // Remove controls: one per link, DELETEs the link endpoint.
  var removes = els.filter(isRemoveEl);
  assertEq(removes.length, 3, "one remove/unlink control per link");
  __fetches = [];
  fireClick(removes[0]);
  var deleteCalls = __fetches.filter(function (f) {
    return f.options && f.options.method === "DELETE" && f.url.indexOf("/links/link-") !== -1;
  });
  assertTrue(deleteCalls.length >= 1, "remove control issues DELETE /api/cards/{id}/links/{link_id}, fetches: " + JSON.stringify(__fetches));

  // Empty/missing links arrays render gracefully (no exception).
  renderCardLinks({ id: "card-a" }, undefined);
  renderCardLinks({ id: "card-a", links: undefined }, null);
  renderCardLinks({ id: "card-a", links: [] }, []);
  renderCardLinks(null, null);

  if (typeof print === "function") {
    print("CARD_LINKS_UI_OK");
  } else {
    console.log("CARD_LINKS_UI_OK");
  }
})();
"#;

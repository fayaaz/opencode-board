//! RED-phase tests for chat parity follow-up (OPENCO-107 audit):
//! inline chat send errors, failed-send retry, and reconnect state.
//!
//! Contracts pinned here (see the GREEN implementer's brief):
//!
//! HTML (`static/index.html`):
//! - Live coordinator surface (`#coordinator-chat-section`, NOT the template):
//!   `<p id="coordinator-chat-error" class="chat-shell-error" role="alert" hidden>`
//!   and `<button id="coordinator-chat-retry" class="chat-shell-retry
//!   chat-failed-retry" type="button" hidden>Retry</button>`.
//! - Live session surface (`#session-viewer`): same with
//!   `session-chat-error` / `session-chat-retry` ids.
//! - `#chat-shell-template` carries the coordinator ids (error + retry).
//! - `#live-indicator` is a live region: `role="status" aria-live="polite"`.
//!
//! JS (`static/app.js`) — top-level `function` declarations:
//! - `chatErrorElementFor(surface)` / `chatRetryElementFor(surface)` return
//!   the LIVE elements by id (`coordinator-chat-error`/`session-chat-error`,
//!   `coordinator-chat-retry`/`session-chat-retry`).
//! - `setChatError(surface, message)` sets text + `hidden = !message`;
//!   `clearChatError(surface)` is `setChatError(surface, "")`.
//! - `showChatFailedSend(surface, failed, errorMessage)` stores the failed
//!   send and shows error + Retry; `showChatLoadError(surface, errorMessage)`
//!   stores a load retry and shows error + Retry;
//!   `clearChatFailedSend(surface)` hides/clears both and drops the entry.
//! - `retryFailedChatSend(surface)` re-dispatches the stored entry: send
//!   entries call `sendCoordinatorChatMessage` / `sendSessionChatWith`,
//!   load entries call `loadCoordinatorChat` / `loadSessionMessages`.
//! - `wireChatFailedRetryButtons()` attaches click handlers on the LIVE
//!   retry buttons; it is called from `mountChatShells()` (not only from
//!   `wireEvents()`), and `mountChatShells()` rebinds `shell.error`,
//!   `shell.form` and `shell.retry` to the live elements for both shells.
//! - `SESSION_CHAT_ID_MAP` maps `coordinator-chat-error` ->
//!   `session-chat-error` and `coordinator-chat-retry` -> `session-chat-retry`;
//!   `mountChatShell` exposes `retry` via `.chat-shell-retry`.
//! - `sendCoordinatorChatMessage` catch calls
//!   `showChatFailedSend("coordinator", ...)` (optimistic bubble already
//!   removed); success/attempt clears via `clearChatFailedSend("coordinator")`.
//!   `sendSessionChatWith` catch calls `showChatFailedSend("session", ...)`
//!   AND removes the retained optimistic element (no phantom bubble);
//!   success clears via `clearChatFailedSend("session")`.
//! - `loadCoordinatorChat` wires load failures via
//!   `showChatLoadError("coordinator", ...)` and clears at load start via
//!   `clearChatError("coordinator")`; `renderSessionMessagesError` calls
//!   `showChatLoadError("session", ...)` and sets `role="alert"` on its row.
//! - Reconnect: `setChatConnectionActivity` no longer skips inactive
//!   surfaces, so `setLiveIndicator("Reconnecting…")` announces on both chat
//!   activity indicators even when idle (busy surfaces transition to
//!   "Refreshing transcript…" on Live, as today); `resyncOpenChatSurfaces`
//!   still refetches open surfaces on reconnect.
//!
//! Behavioural harness (node/gjs, `tests/chat_reload_race.rs` pattern) drives
//! the real functions with a stub DOM/fetch: failed coordinator send keeps
//! the draft, shows inline error + Retry, leaves no optimistic bubble, and
//! Retry re-posts and clears; same for session send (where the phantom
//! bubble currently survives); load failures show inline error + working
//! Retry; reconnect announces idle+busy and resyncs open surfaces.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use tower::ServiceExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Static-contract helpers (fetched via build_app oneshot)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-parity-errors-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_text(app: Router, uri: &str) -> String {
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
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn assets() -> (String, String, String) {
    let app = test_app().await;
    let index = get_text(app.clone(), "/").await;
    let js = get_text(app.clone(), "/app.js").await;
    let css = get_text(app, "/style.css").await;
    (index, js, css)
}

fn assert_contains_all(body: &str, context: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{context} should contain all of {needles:?}; missing: {missing:?}"
    );
}

/// Slice of `body` from `start` up to (excluding) `end` (or EOF).
fn segment<'a>(body: &'a str, start: &str, end: &str, what: &str) -> &'a str {
    let s = body
        .find(start)
        .unwrap_or_else(|| panic!("{what} should contain {start:?}"));
    let rest = &body[s..];
    match rest.find(end) {
        Some(off) => &rest[..off],
        None => rest,
    }
}

/// Body of a top-level `function <name>(` declaration, up to the next
/// top-level function declaration (same helper as chat_stream_wiring.rs).
fn function_region<'a>(src: &'a str, name: &str) -> &'a str {
    let needle = format!("function {name}(");
    let start = src
        .find(&needle)
        .unwrap_or_else(|| panic!("app.js should define `{needle}`"));
    let rest = &src[start + needle.len()..];
    let mut end = rest.len();
    for boundary in ["\nfunction ", "\nasync function "] {
        if let Some(index) = rest.find(boundary) {
            end = end.min(index);
        }
    }
    &rest[..end]
}

// ---------------------------------------------------------------------------
// Static contracts: live HTML error/retry regions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn live_surfaces_have_inline_role_alert_error_and_retry_regions() {
    let (index, _js, _css) = assets().await;

    // Live coordinator surface: between the live section and the template.
    let coord = segment(
        &index,
        r#"id="coordinator-chat-section""#,
        r#"<template id="chat-shell-template">"#,
        "live coordinator chat section",
    );
    assert_contains_all(
        coord,
        "live #coordinator-chat-section",
        &[
            r#"id="coordinator-chat-error""#,
            "chat-shell-error",
            r#"role="alert""#,
            "hidden",
            r#"id="coordinator-chat-retry""#,
            "chat-shell-retry",
            "chat-failed-retry",
            ">Retry<",
        ],
    );

    // Live session modal surface.
    let session = segment(
        &index,
        r#"id="session-viewer""#,
        r#"<script src="/app.js">"#,
        "live #session-viewer modal",
    );
    assert_contains_all(
        session,
        "live #session-viewer",
        &[
            r#"id="session-chat-error""#,
            "chat-shell-error",
            r#"role="alert""#,
            "hidden",
            r#"id="session-chat-retry""#,
            "chat-shell-retry",
            "chat-failed-retry",
            ">Retry<",
        ],
    );

    // Template parity: the canonical clone markup carries coordinator ids.
    let template = segment(
        &index,
        r#"<template id="chat-shell-template">"#,
        "</template>",
        "#chat-shell-template",
    );
    assert_contains_all(
        template,
        "#chat-shell-template",
        &[
            r#"id="coordinator-chat-error""#,
            "chat-shell-error",
            r#"role="alert""#,
            r#"id="coordinator-chat-retry""#,
            "chat-shell-retry",
            "chat-failed-retry",
            ">Retry<",
        ],
    );
}

#[tokio::test]
async fn live_indicator_is_an_accessible_live_region() {
    let (index, _js, _css) = assets().await;
    let tag_start = index
        .find(r#"id="live-indicator""#)
        .expect("index.html should contain #live-indicator");
    let tag_end = index[tag_start..]
        .find('>')
        .map(|off| tag_start + off)
        .expect("#live-indicator tag should close");
    let tag = &index[tag_start..=tag_end];
    assert_contains_all(
        tag,
        "#live-indicator tag",
        &[r#"role="status""#, r#"aria-live="polite""#],
    );
    // Both chat activity indicators are live regions too (busy path).
    assert_contains_all(
        &index,
        "index.html chat activity indicators",
        &[
            r#"id="coordinator-chat-activity""#,
            r#"id="session-chat-activity""#,
            r#"role="status""#,
            r#"aria-live="polite""#,
        ],
    );
}

// ---------------------------------------------------------------------------
// Static contracts: JS helpers and wiring regions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_error_helpers_exist_with_expected_contract() {
    let (_index, js, _css) = assets().await;

    let region = function_region(&js, "chatErrorElementFor");
    assert_contains_all(
        region,
        "chatErrorElementFor",
        &["coordinator-chat-error", "session-chat-error"],
    );
    let region = function_region(&js, "chatRetryElementFor");
    assert_contains_all(
        region,
        "chatRetryElementFor",
        &["coordinator-chat-retry", "session-chat-retry"],
    );
    let region = function_region(&js, "setChatError");
    assert_contains_all(region, "setChatError", &["chatErrorElementFor", "hidden"]);
    let region = function_region(&js, "clearChatError");
    assert_contains_all(region, "clearChatError", &[r#"setChatError(surface, "")"#]);
    let region = function_region(&js, "showChatFailedSend");
    assert_contains_all(
        region,
        "showChatFailedSend",
        &["chatErrorElementFor", "chatFailedRetry"],
    );
    let region = function_region(&js, "showChatLoadError");
    assert_contains_all(
        region,
        "showChatLoadError",
        &["chatErrorElementFor", "chatFailedRetry"],
    );
    let region = function_region(&js, "clearChatFailedSend");
    assert_contains_all(
        region,
        "clearChatFailedSend",
        &["clearChatError", "chatFailedRetry"],
    );
    let region = function_region(&js, "retryFailedChatSend");
    assert_contains_all(
        region,
        "retryFailedChatSend",
        &[
            "sendCoordinatorChatMessage",
            "sendSessionChatWith",
            "loadCoordinatorChat",
            "loadSessionMessages",
        ],
    );
    let region = function_region(&js, "wireChatFailedRetryButtons");
    assert_contains_all(
        region,
        "wireChatFailedRetryButtons",
        &[
            "chatRetryElementFor",
            "retryFailedChatSend",
            r#""coordinator""#,
            r#""session""#,
        ],
    );
}

#[tokio::test]
async fn mount_chat_shells_rebind_live_error_form_and_retry() {
    let (_index, js, _css) = assets().await;

    assert_contains_all(
        &js,
        "SESSION_CHAT_ID_MAP entries",
        &[
            r#""coordinator-chat-error": "session-chat-error""#,
            r#""coordinator-chat-retry": "session-chat-retry""#,
        ],
    );

    let region = function_region(&js, "mountChatShell");
    assert_contains_all(
        region,
        "mountChatShell",
        &[".chat-shell-error", "chat-shell-retry"],
    );

    let region = function_region(&js, "mountChatShells");
    assert_contains_all(
        region,
        "mountChatShells live rebinding",
        &[
            "coordinatorChatShell.error",
            r#"$("coordinator-chat-error")"#,
            "sessionChatShell.error",
            r#"$("session-chat-error")"#,
            "coordinatorChatShell.form",
            r#"$("coordinator-chat-form")"#,
            "sessionChatShell.form",
            r#"$("session-chat-form")"#,
            "coordinatorChatShell.retry",
            r#"$("coordinator-chat-retry")"#,
            "sessionChatShell.retry",
            r#"$("session-chat-retry")"#,
            "wireChatFailedRetryButtons()",
        ],
    );
}

#[tokio::test]
async fn send_paths_wire_inline_failed_state() {
    let (_index, js, _css) = assets().await;

    let region = function_region(&js, "sendCoordinatorChatMessage");
    assert_contains_all(
        region,
        "sendCoordinatorChatMessage failure/success wiring",
        &[
            "removeCoordinatorChatOptimistic",
            r#"showChatFailedSend("coordinator""#,
            r#"clearChatFailedSend("coordinator")"#,
        ],
    );

    let region = function_region(&js, "sendSessionChatWith");
    assert_contains_all(
        region,
        "sendSessionChatWith failure/success wiring",
        &[
            r#"showChatFailedSend("session""#,
            r#"clearChatFailedSend("session")"#,
        ],
    );
}

#[tokio::test]
async fn load_paths_wire_inline_error_and_retry() {
    let (_index, js, _css) = assets().await;

    let region = function_region(&js, "loadCoordinatorChat");
    assert_contains_all(
        region,
        "loadCoordinatorChat load-failure wiring",
        &[
            r#"showChatLoadError("coordinator""#,
            r#"clearChatError("coordinator")"#,
        ],
    );

    let region = function_region(&js, "renderSessionMessagesError");
    assert_contains_all(
        region,
        "renderSessionMessagesError inline wiring",
        &[
            r#"showChatLoadError("session""#,
            r#"setAttribute("role", "alert")"#,
        ],
    );

    let region = function_region(&js, "loadSessionMessages");
    assert!(
        region.contains("renderSessionMessagesError"),
        "loadSessionMessages should route load failures through \
         renderSessionMessagesError (which wires the inline error/retry)"
    );
}

#[tokio::test]
async fn reconnect_js_mirrors_to_idle_and_resyncs() {
    let (_index, js, _css) = assets().await;

    let region = function_region(&js, "setChatConnectionActivity");
    assert_contains_all(region, "setChatConnectionActivity", &["updateChatActivity"]);
    assert!(
        !region.contains("if (!state.active) return;"),
        "setChatConnectionActivity must not skip inactive surfaces: idle \
         chats need the reconnect announcement too (accessibility)"
    );

    let region = function_region(&js, "setLiveIndicator");
    assert_contains_all(
        region,
        "setLiveIndicator reconnect mirroring",
        &[r#"setChatConnectionActivity("Reconnecting…""#],
    );

    let region = function_region(&js, "resyncOpenChatSurfaces");
    assert_contains_all(
        region,
        "resyncOpenChatSurfaces reconnect resync path",
        &["loadSessionMessages", "loadCoordinatorChat"],
    );
}

#[tokio::test]
async fn css_styles_failed_retry() {
    let (_index, _js, css) = assets().await;
    assert_contains_all(
        &css,
        "GET /style.css",
        &[
            ".chat-shell-error",
            ".chat-shell-retry",
            ".chat-failed-retry",
        ],
    );
}

// ---------------------------------------------------------------------------
// Behavioural harness (node/gjs, real app.js under a stub DOM/fetch)
// ---------------------------------------------------------------------------

const HARNESS_STUB: &str = r##"
globalThis.localStorage = {
  _m: {},
  getItem: function (k) { return k in this._m ? this._m[k] : null; },
  setItem: function (k, v) { this._m[k] = String(v); },
  removeItem: function (k) { delete this._m[k]; },
};
function __camelData(name) {
  return name.replace(/-([a-z])/g, function (_, c) { return c.toUpperCase(); });
}
function __matchesSimple(el, simple) {
  var base = String(simple || "").trim();
  var attr = null;
  var m = base.match(/\[([^\]]+)\]/);
  if (m) { attr = m[1].trim(); base = base.replace(m[0], ""); }
  if (attr !== null) {
    var eq = attr.indexOf("=");
    var name = eq >= 0 ? attr.slice(0, eq).trim() : attr;
    var val = eq >= 0 ? attr.slice(eq + 1).trim().replace(/^["']|["']$/g, "") : null;
    var actual = null;
    if (name === "id") actual = el.id || null;
    else if (name.indexOf("data-") === 0) {
      var key = __camelData(name.slice(5));
      if (el.dataset && el.dataset[key] !== undefined) actual = String(el.dataset[key]);
      else if (el._attrs && el._attrs[name] !== undefined) actual = String(el._attrs[name]);
    } else if (el._attrs && el._attrs[name] !== undefined) actual = String(el._attrs[name]);
    if (actual === null || actual === undefined) return false;
    if (val !== null && String(actual) !== val) return false;
    if (!base) return true;
  }
  if (!base) return true;
  var parts = base.split(".");
  var tag = parts[0];
  if (tag && tag !== "*" && String(el.tagName || "").toUpperCase() !== tag.toUpperCase()) return false;
  for (var i = 1; i < parts.length; i++) {
    if (parts[i] && !(el.classList && el.classList.contains(parts[i]))) return false;
  }
  return true;
}
function __descendants(root, out) {
  out = out || [];
  (root.children || []).forEach(function (c) { out.push(c); __descendants(c, out); });
  return out;
}
function __select(root, selector, includeRoot) {
  var out = [];
  var seen = new Set();
  function pushAll(list) {
    list.forEach(function (el) { if (!seen.has(el)) { seen.add(el); out.push(el); } });
  }
  String(selector || "").split(",").forEach(function (rawPart) {
    var part = rawPart.trim();
    if (!part) return;
    var tokens = part.replace(/\s*>\s*/g, " > ").split(/\s+/).filter(Boolean);
    var nodes = [root];
    var pendingChild = false;
    tokens.forEach(function (token, idx) {
      if (token === ">") { pendingChild = true; return; }
      if (token === ":scope") { return; }
      var next = [];
      nodes.forEach(function (node) {
        var candidates = [];
        if (pendingChild) candidates = (node.children || []).slice();
        else if (idx === 0 && includeRoot) candidates = [node].concat(__descendants(node));
        else candidates = __descendants(node);
        candidates.forEach(function (c) { if (__matchesSimple(c, token)) next.push(c); });
      });
      nodes = next;
      pendingChild = false;
    });
    pushAll(nodes);
  });
  return out;
}
function makeEl(tag) {
  var el = {
    tagName: String(tag || "div").toUpperCase(),
    id: "", dataset: {}, children: [], _parent: null, _attrs: {}, _listeners: {},
    _html: "", _text: "", hidden: false, value: "", disabled: false,
    style: {}, scrollTop: 0, scrollHeight: 0, clientHeight: 0, files: [], type: "",
  };
  var classSet = new Set();
  Object.defineProperty(el, "className", {
    get: function () { return Array.from(classSet).join(" "); },
    set: function (v) {
      classSet.clear();
      String(v || "").split(/\s+/).forEach(function (c) { if (c) classSet.add(c); });
    },
    enumerable: true,
  });
  el.classList = {
    add: function () { for (var i = 0; i < arguments.length; i++) if (arguments[i]) classSet.add(String(arguments[i])); },
    remove: function () { for (var i = 0; i < arguments.length; i++) classSet.delete(String(arguments[i])); },
    toggle: function (c, force) {
      if (force === true) { classSet.add(c); return true; }
      if (force === false) { classSet.delete(c); return false; }
      if (classSet.has(c)) { classSet.delete(c); return false; }
      classSet.add(c); return true;
    },
    contains: function (c) { return classSet.has(c); },
  };
  Object.defineProperty(el, "textContent", {
    get: function () {
      var t = this._text || "";
      if (this.children && this.children.length) {
        return t + this.children.map(function (c) { return c.textContent || ""; }).join("");
      }
      return t;
    },
    set: function (v) { this._text = String(v == null ? "" : v); this.children = []; },
    enumerable: true,
  });
  Object.defineProperty(el, "innerHTML", {
    get: function () { return this._html; },
    set: function (v) {
      this._html = String(v == null ? "" : v);
      if (this._html === "") this.children = [];
    },
    enumerable: true,
  });
  Object.defineProperty(el, "firstElementChild", {
    get: function () { return this.children && this.children.length ? this.children[0] : null; },
  });
  Object.defineProperty(el, "lastElementChild", {
    get: function () { return this.children && this.children.length ? this.children[this.children.length - 1] : null; },
  });
  function detach(c) {
    if (c && c._parent) {
      var idx = c._parent.children.indexOf(c);
      if (idx >= 0) c._parent.children.splice(idx, 1);
      c._parent = null;
    }
  }
  el.appendChild = function (c) {
    if (c && String(c.tagName || "").toUpperCase() === "#FRAGMENT") {
      var kids = (c.children || []).slice();
      c.children = [];
      kids.forEach(function (k) { el.appendChild(k); });
      return c;
    }
    detach(c);
    c._parent = el;
    el.children.push(c);
    return c;
  };
  el.prepend = function (c) { detach(c); c._parent = el; el.children.unshift(c); return c; };
  el.removeChild = function (c) { detach(c); return c; };
  el.remove = function () { detach(el); };
  el.contains = function (other) {
    var n = other;
    while (n) { if (n === el) return true; n = n._parent; }
    return false;
  };
  el.setAttribute = function (name, val) {
    el._attrs[name] = String(val);
    if (name === "id") el.id = String(val);
    if (name.indexOf("data-") === 0) el.dataset[__camelData(name.slice(5))] = String(val);
  };
  el.getAttribute = function (name) {
    if (name === "id") return el.id || null;
    if (name.indexOf("data-") === 0) {
      var key = __camelData(name.slice(5));
      if (el.dataset && el.dataset[key] !== undefined) return String(el.dataset[key]);
    }
    return el._attrs[name] !== undefined ? el._attrs[name] : null;
  };
  el.hasAttribute = function (name) { return el.getAttribute(name) !== null; };
  el.removeAttribute = function (name) { delete el._attrs[name]; };
  el.addEventListener = function (type, fn) {
    (el._listeners[type] = el._listeners[type] || []).push(fn);
  };
  el.removeEventListener = function () {};
  el.click = function () {
    var ev = { type: "click", target: el, currentTarget: el, preventDefault: function () {}, stopPropagation: function () {} };
    var fns = [];
    var node = el;
    while (node) {
      (node._listeners.click || []).forEach(function (f) { fns.push(f); });
      node = node._parent;
    }
    ((typeof __docListeners !== "undefined" && __docListeners.click) || []).forEach(function (f) { fns.push(f); });
    var results = fns.map(function (f) {
      try { return f(ev); } catch (e) { return Promise.reject(e); }
    });
    return Promise.all(results).then(function () { return undefined; });
  };
  el.focus = function () {}; el.blur = function () {}; el.select = function () {};
  el.scrollIntoView = function () {};
  el.querySelectorAll = function (sel) { return __select(el, sel, false); };
  el.querySelector = function (sel) {
    var r = __select(el, sel, false);
    return r.length ? r[0] : null;
  };
  el.cloneNode = function (deep) {
    var copy = makeEl(el.tagName.toLowerCase());
    copy.id = el.id || "";
    copy.className = el.className || "";
    copy.dataset = Object.assign({}, el.dataset || {});
    copy._attrs = Object.assign({}, el._attrs || {});
    copy._text = el._text || "";
    copy._html = el._html || "";
    copy.hidden = !!el.hidden;
    copy.value = el.value || "";
    copy.disabled = !!el.disabled;
    copy.type = el.type || "";
    if (deep) (el.children || []).forEach(function (c) { copy.appendChild(c.cloneNode(true)); });
    return copy;
  };
  return el;
}
var __elements = new Map();
function __getEl(id) {
  if (!__elements.has(id)) {
    var el = makeEl("div");
    el.id = id;
    __elements.set(id, el);
  }
  return __elements.get(id);
}
function __el(id, className, hidden) {
  var el = __getEl(id);
  if (className !== undefined) el.className = className;
  if (hidden !== undefined) el.hidden = !!hidden;
  return el;
}
var __docListeners = {};
function __docSelect(sel) {
  var roots = [];
  __elements.forEach(function (el) { roots.push(el); });
  if (document.body) roots.push(document.body);
  var out = [];
  var seen = new Set();
  roots.forEach(function (root) {
    [root].concat(__descendants(root)).forEach(function (c) {
      if (!seen.has(c) && __matchesSimple(c, String(sel).split(",")[0].trim())) {
        seen.add(c); out.push(c);
      }
    });
  });
  return out;
}
var __lastSocket = null;
function __WebSocketStub(url) {
  this.url = url; this.readyState = 0; __lastSocket = this;
}
__WebSocketStub.OPEN = 1; __WebSocketStub.CONNECTING = 0;
__WebSocketStub.CLOSING = 2; __WebSocketStub.CLOSED = 3;
globalThis.document = {
  getElementById: function (id) { return __getEl(id); },
  createElement: function (tag) { return makeEl(tag); },
  createTextNode: function (txt) { var n = makeEl("#text"); n._text = String(txt == null ? "" : txt); return n; },
  querySelector: function (sel) { var r = __docSelect(sel); return r.length ? r[0] : null; },
  querySelectorAll: function (sel) { return __docSelect(sel); },
  addEventListener: function (t, f) { (__docListeners[t] = __docListeners[t] || []).push(f); },
  removeEventListener: function () {},
  body: null, documentElement: null, activeElement: null,
};
document.body = makeEl("body");
document.documentElement = makeEl("html");
globalThis.window = globalThis;
globalThis.WebSocket = __WebSocketStub;
globalThis.location = { protocol: "http:", host: "board.test", href: "http://board.test/" };
globalThis.fetch = async () => { throw new Error("unexpected real fetch in harness"); };
globalThis.setTimeout = function () { return 1; };
globalThis.clearTimeout = function () {};
globalThis.setInterval = function () { return 1; };
globalThis.clearInterval = function () {};
globalThis.requestAnimationFrame = function (fn) { if (typeof fn === "function") fn(); return 1; };
globalThis.cancelAnimationFrame = function () {};
"##;

const HARNESS_DRIVER: &str = r##"
function __show(label, value) {
  const out = typeof value === "string" ? value : JSON.stringify(value);
  const text = "===SECTION:" + label + "===\n" + out + "\n===END:" + label + "===";
  if (typeof print === "function") print(text);
  else console.log(text);
}
function __snapshotErr(errEl, retryEl) {
  return {
    errorText: errEl ? String(errEl.textContent || "") : null,
    errorHidden: errEl ? !!errEl.hidden : null,
    retryHidden: retryEl ? !!retryEl.hidden : null,
  };
}
var __realLoadCoordinatorChat = loadCoordinatorChat;
var __realLoadSessionMessages = loadSessionMessages;

// --- template stub mirroring #chat-shell-template markup -------------------
function __tmpl(tag, id, className, text) {
  var el = document.createElement(tag);
  if (id) el.id = id;
  if (className) el.className = className;
  if (text !== undefined) el.textContent = text;
  return el;
}
function __buildShellTemplate() {
  var root = __tmpl("div", "", "chat-shell");
  root.appendChild(__tmpl("h3", "coordinator-chat-title", "chat-shell-title", "Coordinator Chat"));
  root.appendChild(__tmpl("span", "coordinator-chat-subtitle", "chat-shell-subtitle"));
  root.appendChild(__tmpl("span", "coordinator-chat-status", "chat-shell-status"));
  root.appendChild(__tmpl("div", "coordinator-chat-controls", "chat-shell-controls"));
  root.appendChild(__tmpl("div", "coordinator-chat-messages", "chat-shell-transcript"));
  root.appendChild(__tmpl("div", "", "chat-shell-permissions"));
  var form = __tmpl("form", "coordinator-chat-form", "chat-shell-composer");
  form.appendChild(__tmpl("textarea", "coordinator-chat-input", "chat-shell-input"));
  var send = __tmpl("button", "coordinator-chat-send-btn", "chat-shell-send", "Send");
  send.type = "submit";
  form.appendChild(send);
  var stop = __tmpl("button", "coordinator-chat-interrupt-btn", "chat-shell-stop", "Stop");
  stop.hidden = true;
  form.appendChild(stop);
  var file = __tmpl("input", "chat-attach-input", "chat-shell-file");
  file.type = "file";
  form.appendChild(file);
  form.appendChild(__tmpl("div", "chat-attach-chips", "chat-shell-attachments"));
  var err = __tmpl("p", "coordinator-chat-error", "chat-shell-error");
  err.hidden = true;
  err.setAttribute("role", "alert");
  form.appendChild(err);
  var retry = __tmpl("button", "coordinator-chat-retry", "chat-shell-retry chat-failed-retry", "Retry");
  retry.type = "button";
  retry.hidden = true;
  form.appendChild(retry);
  root.appendChild(form);
  var frag = makeEl("#fragment");
  frag.appendChild(root);
  var tpl = __getEl("chat-shell-template");
  tpl.content = frag;
  return tpl;
}

async function runShellParity() {
  __buildShellTemplate();
  var coordErr = __el("coordinator-chat-error", "chat-shell-error", true);
  var sessErr = __el("session-chat-error", "chat-shell-error", true);
  var coordForm = __el("coordinator-chat-form", "chat-shell-composer", false);
  var sessForm = __el("session-chat-form", "chat-shell-composer", false);
  var coordRetry = __el("coordinator-chat-retry", "chat-shell-retry chat-failed-retry", true);
  coordRetry.textContent = "Retry";
  var sessRetry = __el("session-chat-retry", "chat-shell-retry chat-failed-retry", true);
  sessRetry.textContent = "Retry";
  __el("coordinator-chat-messages", "chat-shell-transcript", false);
  __el("session-viewer-body", "chat-shell-transcript", false);
  mountChatShells();
  var r = {
    coordErrorIsLive: !!(coordinatorChatShell && coordinatorChatShell.error === coordErr),
    sessionErrorIsLive: !!(sessionChatShell && sessionChatShell.error === sessErr),
    coordFormIsLive: !!(coordinatorChatShell && coordinatorChatShell.form === coordForm),
    sessionFormIsLive: !!(sessionChatShell && sessionChatShell.form === sessForm),
    coordRetryIsLive: !!(coordinatorChatShell && coordinatorChatShell.retry === coordRetry),
    sessionRetryIsLive: !!(sessionChatShell && sessionChatShell.retry === sessRetry),
  };
  if (coordinatorChatShell && typeof coordinatorChatShell.setError === "function") {
    coordinatorChatShell.setError("shell-boom-coord");
    r.coordSetErrorLiveText = String(coordErr.textContent || "");
    r.coordSetErrorLiveHidden = !!coordErr.hidden;
  }
  if (sessionChatShell && typeof sessionChatShell.setError === "function") {
    sessionChatShell.setError("shell-boom-session");
    r.sessionSetErrorLiveText = String(sessErr.textContent || "");
    r.sessionSetErrorLiveHidden = !!sessErr.hidden;
  }
  coordErr.textContent = ""; coordErr.hidden = true;
  sessErr.textContent = ""; sessErr.hidden = true;
  return r;
}

async function runCoordSend() {
  currentProjectId = "p1";
  isAllProjectsView = false;
  activeCoordinatorSessionId = "c1";
  coordinatorChatQueue = [];
  coordinatorChatSendInFlight = false;
  coordinatorChatPendingTurn = false;
  coordinatorChatPendingTurnId = null;
  pendingChatAttachments = [];
  var list = __el("coordinator-chat-messages", "coordinator-chat-messages chat-shell-transcript", false);
  list.innerHTML = ""; list.children.length = 0;
  var input = __el("coordinator-chat-input", "chat-shell-input", false);
  input.value = "hello coordinator";
  __el("coordinator-chat-send-btn", "chat-shell-send", false);
  __el("coordinator-chat-interrupt-btn", "chat-shell-stop", true);
  __el("coordinator-chat-status", "chat-shell-status", false);
  __el("coordinator-chat-activity", "chat-activity-indicator", true);
  __el("app-message", "", false);
  __el("chat-attach-input", "", false);
  __el("chat-attach-chips", "", false);
  var err = __el("coordinator-chat-error", "chat-shell-error", true);
  err.textContent = ""; err.hidden = true;
  var retry = __el("coordinator-chat-retry", "chat-shell-retry chat-failed-retry", true);
  retry.textContent = "Retry"; retry.hidden = true;
  var posts = [];
  var loadCalls = 0;
  fetchJson = async function (url, options) {
    if (String(url).indexOf("/coordinator-chat") >= 0 && options && options.method === "POST") {
      var payload = {};
      try { payload = JSON.parse(options.body || "{}"); } catch (e) {}
      posts.push(payload.message || null);
      if (posts.length <= 2) throw new Error("boom-coordinator");
      return { turn_id: "t9", status: "ok" };
    }
    throw new Error("unexpected fetchJson url: " + url);
  };
  globalThis.fetchJson = fetchJson;
  loadCoordinatorChat = async function () { loadCalls += 1; };
  loadBoard = async function () {};
  loadCoordinatorStatus = async function () {};
  function snap() {
    var s = __snapshotErr(err, retry);
    s.inputValue = String(input.value || "");
    s.optimisticCount = list.children.filter(function (c) {
      return c.classList && c.classList.contains("coordinator-chat-optimistic");
    }).length;
    s.posts = posts.slice();
    s.loadCalls = loadCalls;
    return s;
  }
  await submitCoordinatorChatForm();
  var afterFail = snap();
  await retry.click();
  var afterRetryFail = snap();
  await retry.click();
  var afterRetryOk = snap();
  return { afterFail: afterFail, afterRetryFail: afterRetryFail, afterRetryOk: afterRetryOk };
}

async function runSessionSend() {
  currentCard = { id: "card9", session_id: "ses9" };
  lastSessionCardId = "card9";
  viewedSessionId = null;
  if (typeof sessionViewStack !== "undefined") sessionViewStack.length = 0;
  sessionChatSendInFlight = false;
  sessionChatSendDepth = 0;
  sessionChatRunning = false;
  sessionChatQueue = [];
  pendingSessionAttachments = [];
  var body = __el("session-viewer-body", "session-viewer-body chat-shell-transcript", false);
  body.innerHTML = ""; body.children.length = 0;
  var viewer = __el("session-viewer", "session-viewer", false);
  viewer.hidden = false;
  var input = __el("session-chat-input", "", false);
  input.value = "hello session";
  __el("session-chat-send-btn", "", false);
  __el("session-chat-stop-btn", "", true);
  __el("session-viewer-status", "chat-shell-status", false);
  __el("session-streaming-indicator", "session-streaming-indicator chat-activity-indicator", true);
  __el("session-chat-activity", "chat-activity-indicator session-chat-activity", true);
  __el("session-chat-typing", "chat-typing", true);
  __el("session-chat-waiting-note", "", true);
  __el("app-message", "", false);
  __el("session-chat-attach-chips", "", false);
  __el("session-attach-chips", "", false);
  var err = __el("session-chat-error", "chat-shell-error", true);
  err.textContent = ""; err.hidden = true;
  var retry = __el("session-chat-retry", "chat-shell-retry chat-failed-retry", true);
  retry.textContent = "Retry"; retry.hidden = true;
  sessionMessageElement = function (msg) {
    var el = document.createElement("div");
    el.className = "sv-user";
    el.textContent = (msg && (msg.text || msg.body)) || "";
    el.dataset.chatKey = (msg && msg.id) || "stub";
    return el;
  };
  globalThis.sessionMessageElement = sessionMessageElement;
  var posts = [];
  var loadCalls = 0;
  fetchJson = async function (url, options) {
    if (String(url).indexOf("/session-prompt") >= 0) {
      var payload = {};
      try { payload = JSON.parse((options && options.body) || "{}"); } catch (e) {}
      posts.push(payload.text || null);
      if (posts.length <= 2) throw new Error("boom-session");
      return {};
    }
    throw new Error("unexpected fetchJson url: " + url);
  };
  globalThis.fetchJson = fetchJson;
  loadSessionMessages = async function () { loadCalls += 1; };
  function snap() {
    var s = __snapshotErr(err, retry);
    s.inputValue = String(input.value || "");
    s.optimisticCount = body.children.filter(function (c) {
      return c.getAttribute && c.getAttribute("data-chat-optimistic") === "true";
    }).length;
    s.posts = posts.slice();
    s.loadCalls = loadCalls;
    return s;
  }
  await sendSessionChatWith("hello session", [], "card9", true);
  var afterFail = snap();
  await retry.click();
  var afterRetryFail = snap();
  await retry.click();
  var afterRetryOk = snap();
  return { afterFail: afterFail, afterRetryFail: afterRetryFail, afterRetryOk: afterRetryOk };
}

async function runCoordLoad() {
  loadCoordinatorChat = __realLoadCoordinatorChat;
  currentProjectId = "p1";
  isAllProjectsView = false;
  activeCoordinatorSessionId = "c1";
  coordinatorChatGeneration = 0;
  coordinatorTranscriptMessages = [];
  var list = __el("coordinator-chat-messages", "coordinator-chat-messages chat-shell-transcript", false);
  list.innerHTML = ""; list.children.length = 0;
  var input = __el("coordinator-chat-input", "", false);
  input.value = "";
  __el("coordinator-chat-send-btn", "", false);
  __el("coordinator-chat-interrupt-btn", "", true);
  __el("coordinator-chat-status", "chat-shell-status", false);
  __el("coordinator-chat-activity", "chat-activity-indicator", true);
  __el("app-message", "", false);
  var err = __el("coordinator-chat-error", "chat-shell-error", true);
  err.textContent = ""; err.hidden = true;
  var retry = __el("coordinator-chat-retry", "chat-shell-retry chat-failed-retry", true);
  retry.textContent = "Retry"; retry.hidden = true;
  populateCoordinatorChatSessionSelect = function () {};
  appendCoordinatorActionChips = function () {};
  renderSessionTranscript = function () {};
  patchChatMessageList = function (container, nodes) {
    if (!container) return;
    container.innerHTML = "";
    (nodes || []).forEach(function (n) { container.appendChild(n); });
  };
  globalThis.patchChatMessageList = patchChatMessageList;
  loadCoordinatorChatSettings = async function () {};
  refreshCoordinatorChatInbox = async function () {};
  var messagesAttempts = 0;
  var calls = [];
  fetchJson = async function (url) {
    var u = String(url);
    if (u.indexOf("/coordinator-chat/messages") >= 0) {
      messagesAttempts += 1;
      calls.push("messages");
      if (messagesAttempts === 1) throw new Error("boom-load-coordinator");
      return {
        session_id: "ses1", messages: [], sessions: [], turns: [],
        active_coordinator_session_id: "c1", coordinator_session_id: "c1",
      };
    }
    if (u.indexOf("/coordinator-chat/transcript") >= 0) {
      calls.push("transcript");
      if (messagesAttempts === 1) throw new Error("boom-load-coordinator");
      return [];
    }
    throw new Error("unexpected fetchJson url: " + url);
  };
  globalThis.fetchJson = fetchJson;
  function snap() {
    var s = __snapshotErr(err, retry);
    s.messagesAttempts = messagesAttempts;
    s.calls = calls.slice();
    return s;
  }
  await loadCoordinatorChat("p1");
  var afterFail = snap();
  await retry.click();
  var afterRetryOk = snap();
  return { afterFail: afterFail, afterRetryOk: afterRetryOk };
}

async function runSessionLoad() {
  loadSessionMessages = __realLoadSessionMessages;
  currentCard = { id: "card9", session_id: "ses9" };
  lastSessionCardId = "card9";
  viewedSessionId = null;
  if (typeof sessionViewStack !== "undefined") sessionViewStack.length = 0;
  sessionTranscriptMessages = [];
  var body = __el("session-viewer-body", "session-viewer-body chat-shell-transcript", false);
  body.innerHTML = ""; body.children.length = 0;
  var viewer = __el("session-viewer", "session-viewer", false);
  viewer.hidden = false;
  __el("session-viewer-session-id", "", false);
  __el("session-viewer-agent-model", "", false);
  __el("session-viewer-title", "", false);
  __el("session-viewer-status", "chat-shell-status", false);
  __el("session-streaming-indicator", "session-streaming-indicator chat-activity-indicator", true);
  __el("session-chat-activity", "chat-activity-indicator", true);
  __el("session-chat-typing", "chat-typing", true);
  __el("session-chat-waiting-note", "", true);
  __el("session-chat-input", "", false);
  __el("session-chat-send-btn", "", false);
  __el("session-chat-stop-btn", "", true);
  __el("app-message", "", false);
  var err = __el("session-chat-error", "chat-shell-error", true);
  err.textContent = ""; err.hidden = true;
  var retry = __el("session-chat-retry", "chat-shell-retry chat-failed-retry", true);
  retry.textContent = "Retry"; retry.hidden = true;
  renderSessionTranscript = function () {};
  patchChatMessageList = function (container, nodes) {
    if (!container) return;
    container.innerHTML = "";
    (nodes || []).forEach(function (n) { container.appendChild(n); });
  };
  globalThis.patchChatMessageList = patchChatMessageList;
  loadSessionGates = async function () { return { sessionPermissions: [], sessionQuestions: [] }; };
  globalThis.loadSessionGates = loadSessionGates;
  var attempts = 0;
  fetchJson = async function (url) {
    var u = String(url);
    if (u.indexOf("/api/cards/card9/messages") >= 0) {
      attempts += 1;
      if (attempts === 1) throw new Error("boom-load-session");
      return [];
    }
    throw new Error("unexpected fetchJson url: " + url);
  };
  globalThis.fetchJson = fetchJson;
  function snap() {
    var s = __snapshotErr(err, retry);
    s.attempts = attempts;
    var svErr = null;
    body.children.forEach(function (c) {
      if (c.classList && c.classList.contains("sv-error") && !svErr) svErr = c;
    });
    s.svErrorRole = svErr && svErr.getAttribute ? svErr.getAttribute("role") : null;
    s.svErrorText = svErr ? String(svErr.textContent || "") : null;
    return s;
  }
  await loadSessionMessages("card9");
  var afterFail = snap();
  await retry.click();
  var afterRetryOk = snap();
  return { afterFail: afterFail, afterRetryOk: afterRetryOk };
}

async function runReconnect() {
  var coordLoads = [];
  var sessLoads = [];
  loadCoordinatorChat = async function (pid) { coordLoads.push(String(pid)); };
  loadSessionMessages = async function (cardId) { sessLoads.push(String(cardId)); };
  globalThis.loadCoordinatorChat = loadCoordinatorChat;
  globalThis.loadSessionMessages = loadSessionMessages;
  currentProjectId = "p1";
  isAllProjectsView = false;
  lastSessionCardId = "card9";
  currentCard = { id: "card9", session_id: "ses9" };
  var viewer = __el("session-viewer", "session-viewer", false);
  viewer.hidden = false;
  var live = __el("live-indicator", "", false);
  var coordAct = __el("coordinator-chat-activity", "chat-activity-indicator coordinator-chat-activity", true);
  var sessAct = __el("session-chat-activity", "chat-activity-indicator session-chat-activity", true);
  var sessStream = __el("session-streaming-indicator", "session-streaming-indicator chat-activity-indicator", true);
  updateChatActivity("coordinator", { running: false });
  updateChatActivity("session", { running: false });
  setLiveIndicator("Reconnecting…");
  var idle = {
    liveText: String(live.textContent || ""),
    coordHidden: !!coordAct.hidden,
    coordText: String(coordAct.textContent || ""),
    sessStreamHidden: !!sessStream.hidden,
    sessStreamText: String(sessStream.textContent || ""),
    sessActHidden: !!sessAct.hidden,
    sessActText: String(sessAct.textContent || ""),
  };
  updateChatActivity("session", { running: true, label: "Waiting for model…", kind: "waiting-model" });
  setLiveIndicator("Reconnecting…");
  // A real outage announces repeatedly (socket close, scheduled retry,
  // connect): the repeat must not downgrade the busy surface to idle-only.
  setLiveIndicator("Reconnecting…");
  var busy = {
    sessStreamText: String(sessStream.textContent || ""),
    sessActText: String(sessAct.textContent || ""),
    coordText: String(coordAct.textContent || ""),
    coordHidden: !!coordAct.hidden,
  };
  setLiveIndicator("Live");
  var afterLive = {
    liveText: String(live.textContent || ""),
    sessStreamText: String(sessStream.textContent || ""),
    sessActText: String(sessAct.textContent || ""),
    coordText: String(coordAct.textContent || ""),
    coordHidden: !!coordAct.hidden,
  };
  coordLoads.length = 0; sessLoads.length = 0;
  resyncOpenChatSurfaces();
  await Promise.resolve(); await Promise.resolve();
  var resync = { coordLoads: coordLoads.slice(), sessLoads: sessLoads.slice() };
  liveHasConnected = true;
  liveSocket = null;
  liveReconnectTimer = null;
  coordLoads.length = 0; sessLoads.length = 0;
  connectLive();
  var sock = __lastSocket;
  var viaConnect = { hasSocket: !!sock, liveText: "" };
  if (sock && typeof sock.onopen === "function") {
    sock.onopen();
    await Promise.resolve(); await Promise.resolve();
  }
  viaConnect.liveText = String(live.textContent || "");
  viaConnect.coordLoads = coordLoads.slice();
  viaConnect.sessLoads = sessLoads.slice();
  return { idle: idle, busy: busy, afterLive: afterLive, resync: resync, viaConnect: viaConnect };
}

async function __harnessMain() {
  var sections = [
    ["SHELL_PARITY", runShellParity],
    ["COORD_SEND", runCoordSend],
    ["SESSION_SEND", runSessionSend],
    ["COORD_LOAD", runCoordLoad],
    ["SESSION_LOAD", runSessionLoad],
    ["RECONNECT", runReconnect],
  ];
  for (var i = 0; i < sections.length; i++) {
    var label = sections[i][0];
    try {
      var result = await sections[i][1]();
      __show(label, result);
    } catch (e) {
      __show(label, { __error: String((e && e.stack) || e) });
    }
  }
}
__harnessMain();
"##;

fn run_harness_once() -> Option<String> {
    let app_js_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let app_js = std::fs::read_to_string(&app_js_path)
        .unwrap_or_else(|e| panic!("static/app.js should be readable ({e})"));
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nsetupOpenInOpenCodeMenus();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_DRIVER}\n");
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-board-chat-parity-errors-{}.js",
        Uuid::new_v4()
    ));
    std::fs::write(&path, &script).expect("harness script should be writable");

    let run = |program: &str| -> Result<std::process::Output, std::io::Error> {
        Command::new(program).arg(&path).output()
    };
    let result = match run("node") {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(
                output.status.success(),
                "node harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            Some(format!("{stdout}\n{stderr}"))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => match run("gjs") {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                assert!(
                    output.status.success(),
                    "gjs harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                    output.status
                );
                Some(format!("{stdout}\n{stderr}"))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!("skipping JS chat-parity-errors harness: neither `node` nor `gjs` found");
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

static HARNESS_OUTPUT: OnceLock<Option<String>> = OnceLock::new();

fn harness_section(label: &str) -> Option<serde_json::Value> {
    let output = HARNESS_OUTPUT.get_or_init(run_harness_once).as_deref()?;
    let start_marker = format!("===SECTION:{label}===");
    let start = output
        .find(&start_marker)
        .unwrap_or_else(|| panic!("harness output should contain section {label}, got:\n{output}"));
    let rest = &output[start + start_marker.len()..];
    let end = rest.find("===END:").unwrap_or(rest.len());
    let text = rest[..end].trim();
    let value: serde_json::Value = serde_json::from_str(text)
        .unwrap_or_else(|e| panic!("harness section {label} should emit JSON ({e}):\n{text}"));
    assert!(
        value.get("__error").is_none(),
        "harness section {label} reported an error:\n{text}"
    );
    Some(value)
}

fn section_or_skip(label: &str) -> Option<serde_json::Value> {
    match harness_section(label) {
        Some(v) => Some(v),
        None => {
            eprintln!("skipping chat-parity-errors harness section {label}: no JS runtime");
            None
        }
    }
}

fn pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
}

#[test]
fn mount_chat_shells_bind_live_error_form_and_retry_elements() {
    let Some(v) = section_or_skip("SHELL_PARITY") else {
        return;
    };
    assert_eq!(
        v.get("coordErrorIsLive").and_then(|x| x.as_bool()),
        Some(true),
        "coordinatorChatShell.error must be the LIVE #coordinator-chat-error element:\n{}",
        pretty(&v)
    );
    assert_eq!(
        v.get("sessionErrorIsLive").and_then(|x| x.as_bool()),
        Some(true),
        "sessionChatShell.error must be the LIVE #session-chat-error element:\n{}",
        pretty(&v)
    );
    assert_eq!(
        v.get("coordFormIsLive").and_then(|x| x.as_bool()),
        Some(true),
        "coordinatorChatShell.form must be the LIVE #coordinator-chat-form:\n{}",
        pretty(&v)
    );
    assert_eq!(
        v.get("sessionFormIsLive").and_then(|x| x.as_bool()),
        Some(true),
        "sessionChatShell.form must be the LIVE #session-chat-form:\n{}",
        pretty(&v)
    );
    assert_eq!(
        v.get("coordRetryIsLive").and_then(|x| x.as_bool()),
        Some(true),
        "coordinatorChatShell.retry must be the LIVE #coordinator-chat-retry:\n{}",
        pretty(&v)
    );
    assert_eq!(
        v.get("sessionRetryIsLive").and_then(|x| x.as_bool()),
        Some(true),
        "sessionChatShell.retry must be the LIVE #session-chat-retry:\n{}",
        pretty(&v)
    );
    assert_eq!(
        v.get("coordSetErrorLiveText").and_then(|x| x.as_str()),
        Some("shell-boom-coord"),
        "coordinator shell setError must write to the live error element:\n{}",
        pretty(&v)
    );
    assert_eq!(
        v.get("sessionSetErrorLiveText").and_then(|x| x.as_str()),
        Some("shell-boom-session"),
        "session shell setError must write to the live error element:\n{}",
        pretty(&v)
    );
}

#[test]
fn coordinator_failed_send_inline_error_retry_draft_and_no_phantom() {
    let Some(v) = section_or_skip("COORD_SEND") else {
        return;
    };
    let fail = &v["afterFail"];
    assert_eq!(
        fail["errorHidden"].as_bool(),
        Some(false),
        "failed coordinator send must show the inline #coordinator-chat-error:\n{}",
        pretty(&v)
    );
    assert!(
        fail["errorText"]
            .as_str()
            .unwrap_or("")
            .contains("boom-coordinator"),
        "inline coordinator error must name the failure:\n{}",
        pretty(&v)
    );
    assert_eq!(
        fail["retryHidden"].as_bool(),
        Some(false),
        "failed coordinator send must show the Retry button:\n{}",
        pretty(&v)
    );
    assert_eq!(
        fail["optimisticCount"].as_i64(),
        Some(0),
        "failed coordinator send must not leave a phantom optimistic bubble:\n{}",
        pretty(&v)
    );
    assert_eq!(
        fail["inputValue"].as_str(),
        Some("hello coordinator"),
        "failed coordinator send must keep/restore the draft:\n{}",
        pretty(&v)
    );

    let retry_fail = &v["afterRetryFail"];
    assert_eq!(
        retry_fail["posts"].as_array().map(|a| a.len()),
        Some(2),
        "clicking Retry must re-post the failed coordinator message:\n{}",
        pretty(&v)
    );
    assert_eq!(
        retry_fail["errorHidden"].as_bool(),
        Some(false),
        "a retry that fails again must re-show the inline error:\n{}",
        pretty(&v)
    );
    assert_eq!(
        retry_fail["retryHidden"].as_bool(),
        Some(false),
        "a retry that fails again must re-show Retry:\n{}",
        pretty(&v)
    );
    assert_eq!(
        retry_fail["optimisticCount"].as_i64(),
        Some(0),
        "a failed retry must not leave a phantom optimistic bubble:\n{}",
        pretty(&v)
    );
    assert_eq!(
        retry_fail["inputValue"].as_str(),
        Some("hello coordinator"),
        "a failed retry must keep the draft:\n{}",
        pretty(&v)
    );

    let ok = &v["afterRetryOk"];
    assert_eq!(
        ok["posts"].as_array().map(|a| a.len()),
        Some(3),
        "second Retry click must post again:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["errorHidden"].as_bool(),
        Some(true),
        "successful retry must hide the inline error:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["errorText"].as_str(),
        Some(""),
        "successful retry must clear the inline error text:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["retryHidden"].as_bool(),
        Some(true),
        "successful retry must hide Retry:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["inputValue"].as_str(),
        Some(""),
        "successful retry must clear the sent draft from the composer:\n{}",
        pretty(&v)
    );
}

#[test]
fn session_failed_send_inline_error_retry_draft_and_no_phantom() {
    let Some(v) = section_or_skip("SESSION_SEND") else {
        return;
    };
    let fail = &v["afterFail"];
    assert_eq!(
        fail["errorHidden"].as_bool(),
        Some(false),
        "failed session send must show the inline #session-chat-error:\n{}",
        pretty(&v)
    );
    assert!(
        fail["errorText"]
            .as_str()
            .unwrap_or("")
            .contains("boom-session"),
        "inline session error must name the failure:\n{}",
        pretty(&v)
    );
    assert_eq!(
        fail["retryHidden"].as_bool(),
        Some(false),
        "failed session send must show the Retry button:\n{}",
        pretty(&v)
    );
    assert_eq!(
        fail["optimisticCount"].as_i64(),
        Some(0),
        "failed session send must remove the optimistic bubble (no phantom):\n{}",
        pretty(&v)
    );
    assert_eq!(
        fail["inputValue"].as_str(),
        Some("hello session"),
        "failed session send must keep/restore the draft:\n{}",
        pretty(&v)
    );

    let retry_fail = &v["afterRetryFail"];
    assert_eq!(
        retry_fail["posts"].as_array().map(|a| a.len()),
        Some(2),
        "clicking Retry must re-post the failed session message:\n{}",
        pretty(&v)
    );
    assert_eq!(
        retry_fail["errorHidden"].as_bool(),
        Some(false),
        "a retry that fails again must re-show the inline session error:\n{}",
        pretty(&v)
    );
    assert_eq!(
        retry_fail["optimisticCount"].as_i64(),
        Some(0),
        "a failed session retry must not leave a phantom optimistic bubble:\n{}",
        pretty(&v)
    );
    assert_eq!(
        retry_fail["inputValue"].as_str(),
        Some("hello session"),
        "a failed session retry must keep the draft:\n{}",
        pretty(&v)
    );

    let ok = &v["afterRetryOk"];
    assert_eq!(
        ok["posts"].as_array().map(|a| a.len()),
        Some(3),
        "second session Retry click must post again:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["errorHidden"].as_bool(),
        Some(true),
        "successful session retry must hide the inline error:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["retryHidden"].as_bool(),
        Some(true),
        "successful session retry must hide Retry:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["inputValue"].as_str(),
        Some(""),
        "successful session retry must clear the sent composer draft:\n{}",
        pretty(&v)
    );
}

#[test]
fn coordinator_load_failure_inline_error_with_working_retry() {
    let Some(v) = section_or_skip("COORD_LOAD") else {
        return;
    };
    let fail = &v["afterFail"];
    assert_eq!(
        fail["errorHidden"].as_bool(),
        Some(false),
        "coordinator load failure must show the inline #coordinator-chat-error:\n{}",
        pretty(&v)
    );
    assert!(
        fail["errorText"]
            .as_str()
            .unwrap_or("")
            .contains("boom-load-coordinator"),
        "inline coordinator load error must name the failure:\n{}",
        pretty(&v)
    );
    assert_eq!(
        fail["retryHidden"].as_bool(),
        Some(false),
        "coordinator load failure must show Retry (reload):\n{}",
        pretty(&v)
    );
    let ok = &v["afterRetryOk"];
    assert!(
        ok["messagesAttempts"].as_i64().unwrap_or(0) >= 2,
        "clicking Retry after a coordinator load failure must reload:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["errorHidden"].as_bool(),
        Some(true),
        "successful coordinator reload must hide the inline error:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["errorText"].as_str(),
        Some(""),
        "successful coordinator reload must clear the inline error:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["retryHidden"].as_bool(),
        Some(true),
        "successful coordinator reload must hide Retry:\n{}",
        pretty(&v)
    );
}

#[test]
fn session_load_failure_inline_error_with_working_retry() {
    let Some(v) = section_or_skip("SESSION_LOAD") else {
        return;
    };
    let fail = &v["afterFail"];
    assert_eq!(
        fail["errorHidden"].as_bool(),
        Some(false),
        "session load failure must show the inline #session-chat-error:\n{}",
        pretty(&v)
    );
    assert!(
        fail["errorText"]
            .as_str()
            .unwrap_or("")
            .contains("boom-load-session"),
        "inline session load error must name the failure:\n{}",
        pretty(&v)
    );
    assert_eq!(
        fail["retryHidden"].as_bool(),
        Some(false),
        "session load failure must show Retry (reload):\n{}",
        pretty(&v)
    );
    assert_eq!(
        fail["svErrorRole"].as_str(),
        Some("alert"),
        "the in-transcript .sv-error row must also be role=alert:\n{}",
        pretty(&v)
    );
    let ok = &v["afterRetryOk"];
    assert!(
        ok["attempts"].as_i64().unwrap_or(0) >= 2,
        "clicking Retry after a session load failure must reload:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["errorHidden"].as_bool(),
        Some(true),
        "successful session reload must hide the inline error:\n{}",
        pretty(&v)
    );
    assert_eq!(
        ok["retryHidden"].as_bool(),
        Some(true),
        "successful session reload must hide Retry:\n{}",
        pretty(&v)
    );
}

#[test]
fn reconnect_announces_idle_and_busy_and_resyncs_open_surfaces() {
    let Some(v) = section_or_skip("RECONNECT") else {
        return;
    };
    let idle = &v["idle"];
    assert!(
        idle["liveText"]
            .as_str()
            .unwrap_or("")
            .contains("Reconnecting"),
        "global live indicator must show Reconnecting…:\n{}",
        pretty(&v)
    );
    assert_eq!(
        idle["coordHidden"].as_bool(),
        Some(false),
        "idle coordinator chat activity must be visible while reconnecting:\n{}",
        pretty(&v)
    );
    assert!(
        idle["coordText"]
            .as_str()
            .unwrap_or("")
            .contains("Reconnecting"),
        "idle coordinator chat activity must announce Reconnecting…:\n{}",
        pretty(&v)
    );
    let idle_session_visible = (idle["sessStreamHidden"].as_bool() == Some(false)
        && idle["sessStreamText"]
            .as_str()
            .unwrap_or("")
            .contains("Reconnecting"))
        || (idle["sessActHidden"].as_bool() == Some(false)
            && idle["sessActText"]
                .as_str()
                .unwrap_or("")
                .contains("Reconnecting"));
    assert!(
        idle_session_visible,
        "idle session chat activity must announce Reconnecting…:\n{}",
        pretty(&v)
    );

    let busy = &v["busy"];
    let busy_session_reconnecting = busy["sessStreamText"]
        .as_str()
        .unwrap_or("")
        .contains("Reconnecting")
        || busy["sessActText"]
            .as_str()
            .unwrap_or("")
            .contains("Reconnecting");
    assert!(
        busy_session_reconnecting,
        "busy session chat must announce Reconnecting…:\n{}",
        pretty(&v)
    );
    assert!(
        busy["coordText"]
            .as_str()
            .unwrap_or("")
            .contains("Reconnecting"),
        "the other (idle) surface must also announce Reconnecting…:\n{}",
        pretty(&v)
    );

    let after_live = &v["afterLive"];
    let refreshing = after_live["sessStreamText"]
        .as_str()
        .unwrap_or("")
        .contains("Refreshing")
        || after_live["sessActText"]
            .as_str()
            .unwrap_or("")
            .contains("Refreshing");
    assert!(
        refreshing,
        "busy surface must transition to Refreshing transcript… on reconnect:\n{}",
        pretty(&v)
    );
    assert_eq!(
        after_live["coordHidden"].as_bool(),
        Some(true),
        "idle surface must settle back to hidden on Live (no frozen indicator):\n{}",
        pretty(&v)
    );

    let resync = &v["resync"];
    assert_eq!(
        resync["coordLoads"].as_array().map(|a| a.len()),
        Some(1),
        "reconnect resync must reload the coordinator chat:\n{}",
        pretty(&v)
    );
    assert_eq!(
        resync["sessLoads"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|x| x.as_str()),
        Some("card9"),
        "reconnect resync must reload the open session chat:\n{}",
        pretty(&v)
    );

    let via = &v["viaConnect"];
    assert_eq!(
        via["hasSocket"].as_bool(),
        Some(true),
        "connectLive must create a socket:\n{}",
        pretty(&v)
    );
    assert!(
        via["coordLoads"].as_array().map(|a| a.len()).unwrap_or(0) >= 1
            && via["sessLoads"].as_array().map(|a| a.len()).unwrap_or(0) >= 1,
        "WebSocket onopen after a previous connect must resync open surfaces:\n{}",
        pretty(&v)
    );
}

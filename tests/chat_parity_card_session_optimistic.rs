//! RED-phase tests for OPENCO-109: card-session optimistic message
//! reconciliation + failed-send state (coordinator-chat parity follow-up
//! from OPENCO-107, `docs/coordinator-chat-parity.md`).
//!
//! Gap under test (message identity / retry-error states, card-session
//! surface only):
//! - `appendOptimisticSessionMessage` keys the optimistic bubble by a
//!   fresh `optimistic-<Date.now()>` minted twice (message id and
//!   `dataset.chatKey` disagree), and
//! - `sendSessionChatWith` calls `loadSessionMessages` while
//!   `sessionChatSendInFlight` is true, so `renderSessionTranscript`
//!   passes `keepOptimistic` and `patchChatMessageList` keeps the
//!   optimistic node alongside the durable server echo until the next
//!   poll — duplicated user bubble.
//! - On a rejected send the optimistic node stays as a phantom
//!   successful user message (only the global `#app-message` error),
//!   unlike the coordinator surface which rolls its bubble back.
//!
//! Contract under test (behaviour, not exact internals):
//! 1. `appendOptimisticSessionMessage` mints ONE stable optimistic key
//!    (not two `Date.now()` calls), records the optimistic text for
//!    reconciliation, and still marks `data-chat-optimistic="true"`.
//! 2. `renderSessionTranscript` reconciles card-session optimistic
//!    nodes with the durable transcript (via a
//!    `dropSessionChatOptimisticIfRepresented` helper) even while a
//!    send is in flight — no duplicate, no flash — but never drops an
//!    optimistic node the transcript does not yet represent.
//! 3. The helper matches by durable message id or normalized user
//!    text and removes only represented optimistic nodes.
//! 4. `sendSessionChatWith`'s failure path marks the send failed
//!    inline (`markSessionChatSendFailed` / `data-chat-failed` +
//!    `sv-send-error` + inline Retry) instead of leaving a phantom
//!    successful bubble; the draft restore must not regress.
//!
//! Coverage mirrors `tests/chat_duplicate_render.rs` (static contracts
//! fetched via the in-process Axum app + `tower::ServiceExt::oneshot`)
//! and `tests/chat_optimistic_transcript_preserve.rs` /
//! `tests/session_part_types.rs` (node/gjs DOM-stub harness executing
//! the real `app.js`, boot calls stripped). DOM scenarios drive the
//! shared fixture `tests/fixtures/opencode_v2_chat_transcript.json`
//! (`msg_u_1` = "Start the audit.", `msg_u_2` = unrelated user text).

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

const TRANSCRIPT_FIXTURE: &str = "tests/fixtures/opencode_v2_chat_transcript.json";
const FIXTURE_USER_TEXT: &str = "Start the audit.";

// ---------------------------------------------------------------------------
// In-process app harness (chat_duplicate_render.rs pattern)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-card-session-optimistic-{}.sqlite",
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
        "GET {uri} should be 200 unauthenticated, got status {}",
        response.status()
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

/// The body of a top-level `function <name>(` declaration, up to the next
/// top-level function declaration (`function` or `async function`).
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

fn snippet(region: &str) -> String {
    let trimmed = region.trim();
    if trimmed.chars().count() > 900 {
        format!("{}…", trimmed.chars().take(900).collect::<String>())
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

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

// ---------------------------------------------------------------------------
// 1. Static contract: appendOptimisticSessionMessage mints one stable key
//    and records the optimistic text, still marked optimistic.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn append_optimistic_session_message_mints_one_stable_key_and_records_text() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let region = function_region(&js, "appendOptimisticSessionMessage");

    assert_contains_all(
        region,
        "appendOptimisticSessionMessage (optimistic bubble must stay \
         marked so reconciliation/failure handling can find it)",
        &["data-chat-optimistic", "dataset.chatKey"],
    );

    let date_now_count = region.matches("Date.now()").count();
    assert!(
        date_now_count <= 1,
        "appendOptimisticSessionMessage must mint ONE stable optimistic \
         key (a single Date.now() — or a counter/uuid — reused for both \
         the message id and dataset.chatKey), not two separate \
         Date.now() calls whose keys disagree; found {date_now_count} \
         Date.now() calls. Region excerpt:\n{}",
        snippet(region)
    );

    let lower = region.to_lowercase();
    assert!(
        lower.contains("optimistictext")
            || lower.contains("optimistic-text")
            || lower.contains("data-chat-optimistic-text"),
        "appendOptimisticSessionMessage must record the optimistic \
         message text for reconciliation (e.g. dataset.optimisticText / \
         data-chat-optimistic-text / a sessionChatOptimisticText \
         variable), mirroring the fixture user text {FIXTURE_USER_TEXT:?} \
         the DOM harness sends. Region excerpt:\n{}",
        snippet(region)
    );
}

// ---------------------------------------------------------------------------
// 2. Static contract: renderSessionTranscript reconciles the card-session
//    (non-coordinator) optimistic node with the durable transcript.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn render_session_transcript_reconciles_card_session_optimistic_nodes() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let region = function_region(&js, "renderSessionTranscript");

    assert!(
        region.contains("dropSessionChatOptimisticIfRepresented"),
        "renderSessionTranscript must reconcile card-session optimistic \
         nodes with the durable transcript by calling \
         dropSessionChatOptimisticIfRepresented for the non-coordinator \
         surface (including while sessionChatSendInFlight is true — \
         keepOptimistic alone leaves the duplicate bubble until the next \
         poll). Region excerpt:\n{}",
        snippet(region)
    );
}

// ---------------------------------------------------------------------------
// 3. Static contract: the drop helper exists and matches optimistic nodes
//    by durable id or normalized user text, removing only represented ones.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drop_session_chat_optimistic_helper_matches_by_id_or_normalized_text() {
    // The DOM harness keys its scenarios off this fixture text/id.
    let fixture_raw = repo_file(TRANSCRIPT_FIXTURE);
    for needle in ["\"msg_u_1\"", FIXTURE_USER_TEXT, "\"msg_u_2\""] {
        assert!(
            fixture_raw.contains(needle),
            "shared fixture {TRANSCRIPT_FIXTURE} should contain {needle:?} \
             (the DOM scenarios in this file drive msg_u_1/msg_u_2)"
        );
    }

    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    assert!(
        js.contains("function dropSessionChatOptimisticIfRepresented"),
        "app.js should define `function dropSessionChatOptimisticIfRepresented` \
         (the card-session analogue of dropCoordinatorChatOptimisticIfRepresented) \
         to drop only optimistic nodes a durable transcript node represents"
    );
    let region = function_region(&js, "dropSessionChatOptimisticIfRepresented");

    assert_contains_all(
        region,
        "dropSessionChatOptimisticIfRepresented (target the optimistic \
         node and remove it only when represented)",
        &["data-chat-optimistic", ".remove()"],
    );

    let lower = region.to_lowercase();
    assert!(
        lower.contains("normalize")
            || region.contains("\\s+")
            || region.contains(".trim()"),
        "dropSessionChatOptimisticIfRepresented must match by normalized \
         user text (whitespace-normalized/trimmed comparison against the \
         durable user messages, e.g. fixture {FIXTURE_USER_TEXT:?}) or by \
         durable message id. Region excerpt:\n{}",
        snippet(region)
    );
    assert!(
        region.contains("includes")
            || region.contains("sessionMessageKey")
            || region.contains("chatKey")
            || region.contains("=== ")
            || region.contains("== \"s:"),
        "dropSessionChatOptimisticIfRepresented must actually compare the \
         optimistic node against durable transcript entries (includes / \
         durable chatKey or sessionMessageKey match), not unconditionally \
         remove every optimistic node. Region excerpt:\n{}",
        snippet(region)
    );
    assert!(
        region.contains("sv-user")
            || region.contains("data-session-key")
            || region.contains("sessionMessageKey")
            || region.contains("\"s:"),
        "dropSessionChatOptimisticIfRepresented must target the \
         card-session surface (durable .sv-user nodes / data-session-key \
         / s:<id> keys from renderSessionTranscript). Region excerpt:\n{}",
        snippet(region)
    );
}

// ---------------------------------------------------------------------------
// 4. Static contract: sendSessionChatWith failure path marks the send
//    failed inline with Retry instead of leaving a phantom bubble.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_session_chat_failure_marks_failed_with_inline_retry() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let region = function_region(&js, "sendSessionChatWith");

    let has_helper = region.contains("markSessionChatSendFailed");
    let has_inline_failed =
        region.contains("data-chat-failed") || region.contains("sv-send-error");
    let has_retry =
        region.contains("chat-send-retry-btn") || region.contains("Retry");
    assert!(
        has_helper || (has_inline_failed && has_retry),
        "sendSessionChatWith's failure path must call a failed-send helper \
         (markSessionChatSendFailed) or render an inline data-chat-failed / \
         .sv-send-error row with a Retry button — not only setMessage while \
         leaving the optimistic bubble as a phantom successful user message \
         (helper={has_helper}, inline-failed={has_inline_failed}, \
         retry={has_retry}). Region excerpt:\n{}",
        snippet(region)
    );
    if has_helper {
        assert!(
            js.contains("function markSessionChatSendFailed"),
            "sendSessionChatWith calls markSessionChatSendFailed but app.js \
             never defines `function markSessionChatSendFailed`"
        );
    }
}

// ---------------------------------------------------------------------------
// 5+6. DOM harness: real appendOptimisticSessionMessage /
// renderSessionTranscript / sendSessionChatWith against a FakeEl DOM,
// driven by the shared fixture. Run under node, falling back to gjs;
// skipped only when neither runner exists.
// ---------------------------------------------------------------------------

const HARNESS_STUB: &str = r###"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
function __camelData(attr) {
  return attr.slice(5).replace(/-([a-z])/g, function (_, c) { return c.toUpperCase(); });
}
class FakeEl {
  constructor(tag) {
    this.tagName = String(tag || "div").toUpperCase();
    this.children = [];
    this.dataset = {};
    this.style = { setProperty: () => {}, getPropertyValue: () => "", removeProperty: () => {} };
    this._className = "";
    this._text = "";
    this._html = "";
    this._attrs = {};
    this._first = null;
    this.parentNode = null;
    this.parentElement = null;
    this.id = "";
    this.hidden = false;
    this.value = "";
    this.checked = false;
    this.disabled = false;
    this.open = false;
    this.scrollTop = 0;
    this.scrollHeight = 100;
    this.clientHeight = 100;
    this.nodeValue = null;
    this.onclick = null;
    this._listeners = {};
    const self = this;
    const setOf = () => new Set(self._className.split(/\s+/).filter(Boolean));
    this.classList = {
      add: (...cs) => { const s = setOf(); cs.forEach((c) => s.add(c)); self._className = [...s].join(" "); },
      remove: (...cs) => { const s = setOf(); cs.forEach((c) => s.delete(c)); self._className = [...s].join(" "); },
      toggle: (c, force) => {
        const s = setOf();
        if (force === undefined) { if (s.has(c)) s.delete(c); else s.add(c); }
        else if (force) s.add(c); else s.delete(c);
        self._className = [...s].join(" ");
        return s.has(c);
      },
      contains: (c) => setOf().has(c),
    };
  }
  get className() { return this._className; }
  set className(v) { this._className = String(v || ""); }
  get textContent() { return this._text + this.children.map((c) => c.textContent).join(""); }
  set textContent(v) {
    this._text = String(v == null ? "" : v);
    this.children.forEach((c) => { c.parentNode = null; c.parentElement = null; });
    this.children = [];
    this._first = null;
    if (this.tagName === "#TEXT") this.nodeValue = this._text;
  }
  get innerHTML() { return this._html; }
  set innerHTML(v) {
    this._html = String(v == null ? "" : v);
    this.children.forEach((c) => { c.parentNode = null; c.parentElement = null; });
    this.children = [];
    this._first = null;
    if (this._html === "") { this._text = ""; return; }
    this._text = this._html.replace(/<[^>]*>/g, " ");
    const tagM = this._html.match(/<([a-zA-Z][\w-]*)[^>]*>/);
    if (tagM) {
      const child = new FakeEl(tagM[1]);
      child._html = this._html;
      child._text = this._text;
      const tagStr = tagM[0];
      const clsM = tagStr.match(/class="([^"]*)"/);
      if (clsM) child._className = clsM[1];
      const idM = tagStr.match(/\bid="([^"]*)"/);
      if (idM) child.id = idM[1];
      const attrRe = /(data-[\w-]+)="([^"]*)"/g;
      let am;
      while ((am = attrRe.exec(tagStr)) !== null) {
        child._attrs[am[1]] = am[2];
        child.dataset[__camelData(am[1])] = am[2];
      }
      this._first = child;
      this.children.push(child);
      child.parentNode = this;
      child.parentElement = this;
    }
  }
  get outerHTML() {
    if (this._html) return this._html;
    const cls = this._className ? ' class="' + this._className + '"' : "";
    return "<" + this.tagName.toLowerCase() + cls + ">" + this.textContent + "</" + this.tagName.toLowerCase() + ">";
  }
  get firstElementChild() {
    if (this._first) return this._first;
    for (const c of this.children) { if (c.tagName !== "#TEXT") return c; }
    return null;
  }
  get firstChild() { return this.children.length ? this.children[0] : null; }
  get nextSibling() {
    if (!this.parentNode) return null;
    const i = this.parentNode.children.indexOf(this);
    return i >= 0 && i + 1 < this.parentNode.children.length ? this.parentNode.children[i + 1] : null;
  }
  get previousSibling() {
    if (!this.parentNode) return null;
    const i = this.parentNode.children.indexOf(this);
    return i > 0 ? this.parentNode.children[i - 1] : null;
  }
  _detach() {
    if (this.parentNode) {
      const i = this.parentNode.children.indexOf(this);
      if (i >= 0) this.parentNode.children.splice(i, 1);
      this.parentNode = null;
      this.parentElement = null;
    }
  }
  appendChild(child) {
    if (!child) return child;
    if (child.tagName === "#FRAGMENT") {
      child.children.slice().forEach((c) => this.appendChild(c));
      return child;
    }
    child._detach();
    child.parentNode = this;
    child.parentElement = this;
    this.children.push(child);
    return child;
  }
  insertBefore(child, ref) {
    if (!child) return child;
    if (child === ref) return child;
    if (child.tagName === "#FRAGMENT") {
      child.children.slice().forEach((c) => this.insertBefore(c, ref));
      return child;
    }
    child._detach();
    child.parentNode = this;
    child.parentElement = this;
    if (!ref) { this.children.push(child); return child; }
    const i = this.children.indexOf(ref);
    if (i < 0) this.children.push(child);
    else this.children.splice(i, 0, child);
    return child;
  }
  prepend(child) { return this.insertBefore(child, this.children.length ? this.children[0] : null); }
  removeChild(child) {
    const i = this.children.indexOf(child);
    if (i >= 0) { this.children.splice(i, 1); child.parentNode = null; child.parentElement = null; }
    return child;
  }
  replaceChild(newChild, oldChild) {
    const i = this.children.indexOf(oldChild);
    this.removeChild(oldChild);
    this.insertBefore(newChild, i >= 0 && i < this.children.length ? this.children[i] : null);
    return oldChild;
  }
  after(node) { if (this.parentNode) this.parentNode.insertBefore(node, this.nextSibling); }
  before(node) { if (this.parentNode) this.parentNode.insertBefore(node, this); }
  remove() { this._detach(); }
  setAttribute(k, v) {
    this._attrs[k] = String(v);
    if (k === "class") this.className = String(v);
    if (k === "id") this.id = String(v);
    if (String(k).indexOf("data-") === 0) this.dataset[__camelData(String(k))] = String(v);
  }
  getAttribute(k) {
    if (k in this._attrs) return this._attrs[k];
    if (k === "class" && this._className) return this._className;
    if (k === "id" && this.id) return this.id;
    if (String(k).indexOf("data-") === 0) {
      const camel = __camelData(String(k));
      if (camel in this.dataset) return String(this.dataset[camel]);
    }
    return null;
  }
  hasAttribute(k) {
    if (k in this._attrs) return true;
    if (k === "class" && this._className) return true;
    if (k === "id" && this.id) return true;
    if (String(k).indexOf("data-") === 0) return __camelData(String(k)) in this.dataset;
    return false;
  }
  removeAttribute(k) {
    delete this._attrs[k];
    if (k === "class") this._className = "";
    if (k === "id") this.id = "";
    if (String(k).indexOf("data-") === 0) delete this.dataset[__camelData(String(k))];
  }
  addEventListener(type, fn) {
    if (!this._listeners[type]) this._listeners[type] = [];
    this._listeners[type].push(fn);
  }
  removeEventListener() {}
  focus() {}
  blur() {}
  scrollIntoView() {}
  click() {
    const ev = { preventDefault: () => {}, stopPropagation: () => {}, target: this };
    const hs = (this._listeners.click || []).slice();
    let result;
    for (const h of hs) { result = h(ev); }
    if (typeof this.onclick === "function") result = this.onclick(ev);
    return result;
  }
  closest(sel) {
    let el = this;
    while (el) {
      const parsed = el._parseSelectorPart(String(sel).trim());
      if (el._matchesParsed(parsed)) return el;
      el = el.parentNode;
    }
    return null;
  }
  _walk(out) { for (const c of this.children) { out.push(c); c._walk(out); } return out; }
  _parseSelectorPart(part) {
    let s = String(part || "").trim();
    let tag = null;
    const classes = [];
    const attrs = [];
    let id = null;
    const tagM = s.match(/^([a-zA-Z][\w-]*|\*)/);
    if (tagM && tagM[1] !== "*") { tag = tagM[1]; s = s.slice(tagM[1].length); }
    else if (tagM) { s = s.slice(1); }
    const re = /\.([\w-]+)|#([\w-]+)|\[\s*([^\]\s=]+)(?:\s*=\s*"([^"]*)"|\s*=\s*'([^']*)'|\s*=\s*([^\]\s]+))?\s*\]|::?[a-zA-Z-]+(?:\([^)]*\))?/g;
    let m;
    while ((m = re.exec(s)) !== null) {
      if (m[1]) classes.push(m[1]);
      else if (m[2]) id = m[2];
      else if (m[3]) attrs.push({ name: m[3], value: m[4] !== undefined ? m[4] : (m[5] !== undefined ? m[5] : m[6]) });
    }
    return { tag, classes, attrs, id };
  }
  _matchesParsed(parsed) {
    if (parsed.tag && this.tagName !== String(parsed.tag).toUpperCase()) return false;
    for (const c of parsed.classes) { if (!(this.classList && this.classList.contains(c))) return false; }
    for (const a of parsed.attrs) {
      if (a.value === undefined) { if (!this.hasAttribute(a.name)) return false; }
      else if (this.getAttribute(a.name) !== String(a.value)) return false;
    }
    if (parsed.id && this.id !== parsed.id) return false;
    return true;
  }
  querySelectorAll(sel) {
    if (!sel) return [];
    const results = [];
    for (const rawPart of String(sel).split(",")) {
      let part = rawPart.trim();
      if (!part) continue;
      let direct = false;
      if (part.indexOf(":scope") === 0) {
        direct = true;
        part = part.replace(/^:scope\s*>\s*/, "").replace(/^:scope\s+/, "");
      }
      // A single-segment selector is all app.js uses here; if a compound
      // descendant selector slips through, match on its last segment.
      if (!/^\[[^\]]*\]\s*$/.test(part)) {
        const segs = part.split(/\s*>\s*|\s+/).filter(Boolean);
        if (segs.length > 1) { direct = false; part = segs[segs.length - 1]; }
      }
      const parsed = this._parseSelectorPart(part);
      const pool = direct ? this.children.slice() : this._walk([]);
      for (const el of pool) {
        if (el._matchesParsed(parsed) && results.indexOf(el) < 0) results.push(el);
      }
    }
    return results;
  }
  querySelector(sel) { const r = this.querySelectorAll(sel); return r.length ? r[0] : null; }
  normalize() {}
}
const __byId = {};
globalThis.document = {
  createElement: (t) => new FakeEl(t),
  createTextNode: (t) => {
    const e = new FakeEl("#text");
    e._text = String(t == null ? "" : t);
    e.nodeValue = e._text;
    return e;
  },
  createDocumentFragment: () => new FakeEl("#fragment"),
  getElementById: (id) => {
    if (!__byId[id]) { __byId[id] = new FakeEl("div"); __byId[id].id = id; }
    return __byId[id];
  },
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  body: new FakeEl("body"),
  documentElement: new FakeEl("html"),
  activeElement: null,
  execCommand: () => false,
};
try { globalThis.window = globalThis; } catch (e) { /* gjs module scope */ }
try { if (!globalThis.navigator) globalThis.navigator = { userAgent: "harness" }; } catch (e) {}
try { globalThis.location = { href: "http://127.0.0.1/", search: "", pathname: "/" }; } catch (e) {}
globalThis.fetch = async () => { throw new Error("network down"); };
globalThis.WebSocket = function () {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.requestAnimationFrame = (fn) => { try { fn(); } catch (e) {} return 1; };
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.NodeFilter = { SHOW_TEXT: 4, FILTER_ACCEPT: 1, FILTER_REJECT: 3 };
globalThis.setInterval = () => 1;
globalThis.clearInterval = () => {};
"###;

const HARNESS_DRIVER: &str = r###"
function __line(label, value) { console.log(label + "=" + value); }
function __walk(el, out) {
  (el.children || []).forEach((c) => { out.push(c); __walk(c, out); });
  return out;
}
function __all(root) { return __walk(root, []); }
function __countText(root, needle) {
  const t = String((root && root.textContent) || "");
  let n = 0;
  let idx = 0;
  for (;;) {
    const i = t.indexOf(needle, idx);
    if (i < 0) break;
    n += 1;
    idx = i + needle.length;
  }
  return n;
}
function __isFailed(el) {
  return !!el && typeof el.hasAttribute === "function" &&
    (el.hasAttribute("data-chat-failed") ||
      (el.classList && el.classList.contains("sv-send-error")));
}
function __isOptimistic(el) {
  return !!el && typeof el.hasAttribute === "function" && el.hasAttribute("data-chat-optimistic");
}
function __isUser(el) { return !!el && el.classList && el.classList.contains("sv-user"); }
function __squash(s) { return String(s || "").replace(/\s+/g, " ").trim(); }

(async function () {
  const bodyEl = document.getElementById("session-viewer-body");
  const viewerEl = document.getElementById("session-viewer");
  const inputEl = document.getElementById("session-chat-input");
  viewerEl.hidden = false;
  const userText = "Start the audit.";
  const msgU1 = FIXTURE.data.find((m) => m.id === "msg_u_1");
  const msgU2 = FIXTURE.data.find((m) => m.id === "msg_u_2");

  // Scenario A: transcript reload while the send is in flight must
  // reconcile the optimistic bubble with the durable server echo.
  try {
    currentCard = { id: "card1", session_id: "ses_parity" };
    sessionChatSendInFlight = true;
    sessionChatRunning = false;
    sessionChatSendDepth = 0;
    bodyEl.innerHTML = "";
    appendOptimisticSessionMessage(userText, []);
    const optBefore = __all(bodyEl).filter(__isOptimistic);
    __line("OPT_BEFORE_COUNT", optBefore.length);
    __line("OPT_BEFORE_KEY", optBefore.length ? (optBefore[0].dataset.chatKey || "") : "");
    renderSessionTranscript([msgU1], bodyEl, currentCard);
    const allA = __all(bodyEl);
    const usersA = allA.filter(__isUser);
    __line("USER_COUNT_AFTER_RECONCILE", usersA.length);
    __line("USER_KEYS_AFTER_RECONCILE", usersA.map((e) => e.dataset.chatKey || "").join(","));
    __line("OPT_COUNT_AFTER_RECONCILE", allA.filter(__isOptimistic).length);
    __line("TEXT_COUNT_AFTER_RECONCILE", __countText(bodyEl, userText));
  } catch (e) {
    __line("SCENARIO_A_ERROR", __squash((e && (e.stack || e.message)) || e).slice(0, 300));
    __line("OPT_BEFORE_COUNT", "ERROR");
    __line("USER_COUNT_AFTER_RECONCILE", "ERROR");
    __line("USER_KEYS_AFTER_RECONCILE", "ERROR");
    __line("OPT_COUNT_AFTER_RECONCILE", "ERROR");
    __line("TEXT_COUNT_AFTER_RECONCILE", "ERROR");
  }

  // Scenario A2 (guard): an unrelated transcript message must NOT drop
  // a still-unrepresented optimistic bubble.
  try {
    bodyEl.innerHTML = "";
    currentCard = { id: "card1", session_id: "ses_parity" };
    sessionChatSendInFlight = true;
    sessionChatRunning = false;
    sessionChatSendDepth = 0;
    appendOptimisticSessionMessage(userText, []);
    renderSessionTranscript([msgU2], bodyEl, currentCard);
    const allA2 = __all(bodyEl);
    __line("OPT_COUNT_UNRELATED", allA2.filter(__isOptimistic).length);
    __line("USER_COUNT_UNRELATED", allA2.filter(__isUser).length);
    __line("USER_KEYS_UNRELATED", allA2.filter(__isUser).map((e) => e.dataset.chatKey || "").join(","));
  } catch (e) {
    __line("SCENARIO_A2_ERROR", __squash((e && (e.stack || e.message)) || e).slice(0, 300));
    __line("OPT_COUNT_UNRELATED", "ERROR");
    __line("USER_COUNT_UNRELATED", "ERROR");
    __line("USER_KEYS_UNRELATED", "ERROR");
  }

  // Scenario B: a rejected send must drop/mark the optimistic bubble
  // as failed inline (error + Retry), not leave a phantom success.
  try {
    bodyEl.innerHTML = "";
    currentCard = { id: "card1", session_id: "ses_parity" };
    sessionChatSendInFlight = false;
    sessionChatSendDepth = 0;
    sessionChatRunning = false;
    pendingSessionAttachments = [];
    viewerEl.hidden = false;
    inputEl.value = "";
    globalThis.fetch = async () => { throw new Error("network down"); };
    let ok = false;
    try {
      ok = await sendSessionChatWith(userText, [], "card1", true);
    } catch (e) {
      __line("SEND_THROW", String((e && e.message) || e));
    }
    __line("SEND_OK", String(ok));
    const allB = __all(bodyEl);
    const failed = allB.filter(__isFailed);
    const optB = allB.filter(__isOptimistic);
    __line("OPT_COUNT_AFTER_FAIL", optB.length);
    __line("SUCCESSFUL_OPT_COUNT_AFTER_FAIL", optB.filter((e) => !__isFailed(e)).length);
    __line("FAILED_COUNT", failed.length);
    __line("FAILED_TEXT", failed.length ? __squash(failed[0].textContent).slice(0, 200) : "");
    __line("FAILED_HAS_ERROR", failed.some((e) => String(e.textContent || "").indexOf("network down") >= 0) ? "1" : "0");
    __line("FAILED_KEY", failed.length ? (failed[0].dataset.chatKey || failed[0].getAttribute("data-chat-key") || "") : "");
    let retryBtns = [];
    failed.forEach((f) => {
      if (f.classList && f.classList.contains("chat-send-retry-btn")) retryBtns.push(f);
      __all(f).filter((e) => e.classList && e.classList.contains("chat-send-retry-btn")).forEach((b) => retryBtns.push(b));
    });
    const anyRetry = allB.filter((e) => e.classList && e.classList.contains("chat-send-retry-btn"));
    __line("RETRY_BTN_COUNT_IN_FAILED", retryBtns.length);
    __line("RETRY_BTN_COUNT_ANY", anyRetry.length);
    const firstRetry = retryBtns[0] || anyRetry[0];
    __line("RETRY_BTN_TEXT", firstRetry ? __squash(firstRetry.textContent) : "");
    __line("NONFAILED_USER_COUNT_AFTER_FAIL", allB.filter((e) => __isUser(e) && !__isFailed(e)).length);
    __line("DRAFT_VALUE", inputEl.value || "");
    // Optional: invoke the inline Retry click listener if present.
    // (Markers above are captured first; a delegating implementation
    // that does not call fetch from a direct click is not asserted on.)
    if (firstRetry) {
      try {
        const p = firstRetry.click();
        if (p && typeof p.then === "function") await p;
        __line("RETRY_CLICK_DONE", "1");
      } catch (e) {
        __line("RETRY_CLICK_DONE", "error:" + String((e && e.message) || e));
      }
    } else {
      __line("RETRY_CLICK_DONE", "no-btn");
    }
  } catch (e) {
    __line("SCENARIO_B_ERROR", __squash((e && (e.stack || e.message)) || e).slice(0, 300));
    __line("SEND_OK", "ERROR");
    __line("SUCCESSFUL_OPT_COUNT_AFTER_FAIL", "ERROR");
    __line("FAILED_COUNT", "ERROR");
    __line("FAILED_HAS_ERROR", "ERROR");
    __line("FAILED_KEY", "ERROR");
    __line("RETRY_BTN_COUNT_IN_FAILED", "ERROR");
    __line("RETRY_BTN_TEXT", "ERROR");
    __line("NONFAILED_USER_COUNT_AFTER_FAIL", "ERROR");
    __line("DRAFT_VALUE", "ERROR");
  }
  console.log("CARD_SESSION_OPTIMISTIC_HARNESS_DONE");
})();
"###;

fn run_harness_once() -> Option<String> {
    let app_js_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let app_js = std::fs::read_to_string(&app_js_path)
        .unwrap_or_else(|e| panic!("static/app.js should be readable ({e})"));
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let fixture_raw = repo_file(TRANSCRIPT_FIXTURE);
    let script = format!(
        "{HARNESS_STUB}\n{stripped}\nconst FIXTURE = {fixture_raw};\n{HARNESS_DRIVER}\n"
    );
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-board-card-session-optimistic-harness-{}.js",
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
                eprintln!(
                    "skipping card-session optimistic harness: neither `node` nor `gjs` found in PATH"
                );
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

fn harness_output() -> Option<String> {
    HARNESS_OUTPUT.get_or_init(run_harness_once).clone()
}

fn marker<'a>(output: &'a str, key: &str) -> &'a str {
    let needle = format!("{key}=");
    let raw = output
        .lines()
        .find(|l| l.contains(&needle))
        .unwrap_or_else(|| panic!("harness output should contain {key}=, got:\n{output}"));
    &raw[raw.find(&needle).expect("key present in matched line") + needle.len()..]
}

fn marker_int(output: &str, key: &str) -> i64 {
    let raw = marker(output, key).trim();
    raw.parse::<i64>()
        .unwrap_or_else(|e| panic!("harness marker {key} should be an integer, got {raw:?} ({e}); harness output:\n{output}"))
}

#[test]
fn card_session_optimistic_reconciles_with_server_echo_without_duplicate() {
    let Some(output) = harness_output() else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert!(
        output.contains("CARD_SESSION_OPTIMISTIC_HARNESS_DONE"),
        "harness should run to completion; got:\n{output}"
    );
    assert!(
        !output.contains("SCENARIO_A_ERROR=TYPEERROR")
            && !output.contains("SCENARIO_A_ERROR=ReferenceError")
            && !output.contains("SCENARIO_A2_ERROR="),
        "reconcile scenarios should not throw in the harness driver; got:\n{output}"
    );

    assert_eq!(
        marker_int(&output, "OPT_BEFORE_COUNT"),
        1,
        "appendOptimisticSessionMessage should add exactly one optimistic \
         bubble before the transcript reload; harness output:\n{output}"
    );
    assert_eq!(
        marker_int(&output, "USER_COUNT_AFTER_RECONCILE"),
        1,
        "after renderSessionTranscript reloads the durable echo \
         (fixture msg_u_1, {FIXTURE_USER_TEXT:?}) while the send is in \
         flight, exactly ONE user bubble should remain (the durable \
         server node) — the optimistic duplicate must be reconciled; \
         harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "USER_KEYS_AFTER_RECONCILE").trim(),
        "s:msg_u_1",
        "the surviving user bubble should be the durable server node \
         (chatKey s:msg_u_1 from the shared fixture); harness output:\n{output}"
    );
    assert_eq!(
        marker_int(&output, "OPT_COUNT_AFTER_RECONCILE"),
        0,
        "no [data-chat-optimistic] node should remain once the durable \
         echo represents it; harness output:\n{output}"
    );
    assert_eq!(
        marker_int(&output, "TEXT_COUNT_AFTER_RECONCILE"),
        1,
        "the sent text {FIXTURE_USER_TEXT:?} should appear exactly once \
         after reconciliation (no duplicate bubble); harness output:\n{output}"
    );

    // Guard: a transcript that does not yet represent the optimistic
    // text must not drop it.
    assert_eq!(
        marker_int(&output, "OPT_COUNT_UNRELATED"),
        1,
        "an unrelated transcript message (fixture msg_u_2) must NOT drop \
         a still-unrepresented optimistic bubble; harness output:\n{output}"
    );
    assert_eq!(
        marker_int(&output, "USER_COUNT_UNRELATED"),
        2,
        "unrelated scenario should keep the durable msg_u_2 bubble plus \
         the still-unrepresented optimistic bubble; harness output:\n{output}"
    );
    let unrelated_keys = marker(&output, "USER_KEYS_UNRELATED");
    assert!(
        unrelated_keys.contains("s:msg_u_2") && unrelated_keys.contains("optimistic-"),
        "unrelated scenario keys should include the durable s:msg_u_2 and \
         the optimistic key; got {unrelated_keys:?}; harness output:\n{output}"
    );
}

#[test]
fn card_session_failed_send_removes_phantom_and_shows_inline_retry() {
    let Some(output) = harness_output() else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert!(
        output.contains("CARD_SESSION_OPTIMISTIC_HARNESS_DONE"),
        "harness should run to completion; got:\n{output}"
    );
    assert!(
        !output.contains("SCENARIO_B_ERROR="),
        "failed-send scenario should not throw in the harness driver; got:\n{output}"
    );

    assert_eq!(
        marker(&output, "SEND_OK").trim(),
        "false",
        "sendSessionChatWith should report failure when the POST rejects \
         (fetch stubbed to throw \"network down\"); harness output:\n{output}"
    );
    assert_eq!(
        marker_int(&output, "SUCCESSFUL_OPT_COUNT_AFTER_FAIL"),
        0,
        "on failure the optimistic bubble must be gone or marked failed — \
         never left as a phantom successful [data-chat-optimistic] user \
         message; harness output:\n{output}"
    );
    assert_eq!(
        marker_int(&output, "NONFAILED_USER_COUNT_AFTER_FAIL"),
        0,
        "on failure no successful-looking .sv-user bubble should remain; \
         harness output:\n{output}"
    );
    let failed_count = marker_int(&output, "FAILED_COUNT");
    assert!(
        failed_count >= 1,
        "on failure an inline failed-send row ([data-chat-failed] / \
         .sv-send-error) should exist inside the session transcript; \
         FAILED_COUNT={failed_count}; harness output:\n{output}"
    );
    assert_eq!(
        marker_int(&output, "FAILED_HAS_ERROR"),
        1,
        "the inline failed-send row should contain the send error \
         (\"network down\"), not only the global #app-message; harness \
         output:\n{output}"
    );
    let failed_key = marker(&output, "FAILED_KEY").trim();
    assert!(
        !failed_key.is_empty(),
        "the failed-send row should carry a chatKey so the incremental \
         patcher can remove/replace it on a later successful render; \
         harness output:\n{output}"
    );
    let retry_count = marker_int(&output, "RETRY_BTN_COUNT_IN_FAILED");
    assert!(
        retry_count >= 1,
        "the failed-send row should contain an inline Retry button \
         (.chat-send-retry-btn); RETRY_BTN_COUNT_IN_FAILED={retry_count}; \
         harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "RETRY_BTN_TEXT").trim(),
        "Retry",
        "the inline failed-send Retry button should be labelled \"Retry\"; \
         harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "DRAFT_VALUE").trim(),
        FIXTURE_USER_TEXT,
        "the existing failed-send draft restore must not regress: the \
         composer draft should be restored to {FIXTURE_USER_TEXT:?}; \
         harness output:\n{output}"
    );
}

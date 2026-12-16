//! RED-phase regression tests: sending a chat message must not flash /
//! flicker on either surface (coordinator chat and card-session chat).
//!
//! Symptom (board card 4a710ef9, recurrence/generalisation of OPENCO-141):
//! after sending, the optimistic bubble and/or its persisted echo blink,
//! vanish, duplicate/reorder, or replay enter animations, and the scroll
//! position jumps — so the transcript looks confused about what was sent.
//!
//! Behaviour under test (all inside the real `static/app.js`):
//!
//! Card-session surface (the main bug):
//! 1. The optimistic user bubble appears immediately, exactly once, and
//!    existing transcript nodes keep DOM identity.
//! 2. A poll (`loadSessionMessages`) while the send is still in flight
//!    (POST unresolved / snapshot has no echo yet) keeps the optimistic
//!    bubble visible, once, in place.
//! 3. A poll after the send's in-flight flag has settled but against a
//!    stale `/messages` snapshot that still has no echo must still keep
//!    the optimistic bubble (no vanish-then-blink when the echo later
//!    arrives), and must not steal the scroll position of a user who is
//!    not near the bottom.
//! 4. When the snapshot finally includes the durable user echo (+ reply),
//!    the optimistic bubble is replaced exactly once and the durable echo
//!    node (itself and its descendants) carries no `msg-enter` /
//!    `chat-enter` replay, unchanged nodes keep DOM identity, order is
//!    old < user < reply, and scroll stays put.
//!
//! Coordinator surface (regression coverage for the OPENCO-141 fix at
//! 60c6763, incl. send -> live-partial race -> reload):
//! 5. The optimistic bubble stays through the post-send reload (incl. a
//!    `handleCoordinatorChatPartial` live arrival during that reload and
//!    a stale-snapshot poll after the send settles), exactly once, with
//!    unchanged-node identity and no scroll jump.
//! 6. The durable coordinator echo renders exactly once, before its
//!    reply, with no enter-animation replay, unchanged-node identity,
//!    and no scroll jump.
//! 7. Switching the open card drops the previous card's optimistic bubble
//!    instead of leaking it (a preserve node is never removed by the
//!    patcher) into the newly opened transcript.
//!
//! Harness: `Config::for_test` + `build_app` driven with
//! `tower::ServiceExt::oneshot` for the served `/app.js`, plus a node/gjs
//! DOM-stub harness (the rich FakeEl pattern from
//! `tests/chat_parity_card_session_optimistic.rs`, with the deferred
//! fetches / manual timer registry pattern from
//! `tests/coordinator_chat_live_flash.rs`) that executes the real
//! `sendSessionChatWith`, `loadSessionMessages`,
//! `appendOptimisticSessionMessage`, `sendCoordinatorChatMessage`,
//! `loadCoordinatorChat`, `handleCoordinatorChatPartial`,
//! `renderSessionTranscript` and `patchChatMessageList` against
//! controllable deferred fetches. No timers/network at runtime.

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

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-send-no-flash-{}.sqlite",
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

/// The served assets carry both surfaces' send/reconcile entry points.
#[tokio::test]
async fn served_app_js_contains_both_chat_send_entry_points() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    for needle in [
        "async function sendSessionChatWith(text, files, cardId, clearComposer)",
        "async function loadSessionMessages(cardId, options)",
        "function appendOptimisticSessionMessage(text, files)",
        "function dropSessionChatOptimisticIfRepresented(container, messages)",
        "async function sendCoordinatorChatMessage(message, files, target)",
        "async function loadCoordinatorChat(projectId)",
        "function handleCoordinatorChatPartial(data)",
        "function renderSessionTranscript(messages, container, card)",
        "function patchChatMessageList(container, desiredNodes, options)",
    ] {
        assert!(
            js.contains(needle),
            "served /app.js should contain {needle:?} (chat send/reconcile entry point)"
        );
    }
}

// ---------------------------------------------------------------------------
// JS harness: rich FakeEl (chat_parity_card_session_optimistic.rs pattern,
// with manual timers added) + deferred fetches (coordinator_chat_live_flash).
// ---------------------------------------------------------------------------

const HARNESS_STUB: &str = r###"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
const __timers = [];
let __nextTimerId = 1;
globalThis.setTimeout = (fn, ms) => { const id = __nextTimerId++; __timers.push({ id, fn, ms }); return id; };
globalThis.clearTimeout = (id) => { const i = __timers.findIndex((t) => t.id === id); if (i >= 0) __timers.splice(i, 1); };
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
  insertAdjacentHTML(pos, html) {
    const host = new FakeEl("div");
    host.innerHTML = html;
    const child = host.firstElementChild;
    if (!child) return;
    if (pos === "beforeend") this.appendChild(child);
    else if (pos === "afterbegin") this.prepend(child);
    else if (pos === "beforebegin" && this.parentNode) this.parentNode.insertBefore(child, this);
    else if (pos === "afterend" && this.parentNode) this.parentNode.insertBefore(child, this.nextSibling);
  }
  contains(node) { return node === this || this._walk([]).indexOf(node) >= 0; }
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
  contains: (node) => {
    let el = node;
    while (el) {
      if (el.id && __byId[el.id] === el) return true;
      el = el.parentNode;
    }
    return false;
  },
  createTreeWalker: () => ({ nextNode: () => null, currentNode: null }),
};
try { globalThis.window = globalThis; } catch (e) { /* gjs module scope */ }
try { if (!globalThis.navigator) globalThis.navigator = { userAgent: "harness" }; } catch (e) {}
try { globalThis.location = { href: "http://127.0.0.1/", search: "", pathname: "/" }; } catch (e) {}
globalThis.fetch = async () => { throw new Error("network down"); };
globalThis.WebSocket = function () {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.requestAnimationFrame = () => 1;
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.NodeFilter = { SHOW_TEXT: 4, FILTER_ACCEPT: 1, FILTER_REJECT: 3 };
globalThis.setInterval = () => 1;
globalThis.clearInterval = () => {};
"###;

const HARNESS_DRIVER: &str = r##"
function __show(label, value) {
  const out = typeof value === "string" ? value : JSON.stringify(value);
  const text = "===SECTION:" + label + "===\n" + out + "\n===END:" + label + "===";
  if (typeof print === "function") print(text);
  else console.log(text);
}
function __try(label, fn) {
  try {
    const v = fn();
    if (v && typeof v.then === "function") {
      return v.then((r) => __show(label, r)).catch((e) => __show(label, "__ERROR__ " + ((e && e.stack) || (e && e.message) || String(e))));
    }
    __show(label, v);
    return Promise.resolve();
  } catch (e) {
    __show(label, "__ERROR__ " + ((e && e.stack) || (e && e.message) || String(e)));
    return Promise.resolve();
  }
}
function __deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}
async function __flushMicro(n) { for (let i = 0; i < (n || 10); i++) await Promise.resolve(); }
function __startTimers() {
  const pending = __timers.splice(0, __timers.length);
  const ps = pending.map((t) => { try { return Promise.resolve(t.fn()); } catch (e) { return Promise.reject(e); } });
  return Promise.allSettled(ps);
}
async function __runTimers() { await __startTimers(); await __flushMicro(5); }

// Peripheral board loads with no bearing on transcript reconciliation.
globalThis.loadBoard = async () => {};
loadBoard = globalThis.loadBoard;
globalThis.loadCoordinatorStatus = async () => {};
loadCoordinatorStatus = globalThis.loadCoordinatorStatus;
globalThis.loadProvidersAndModels = async () => {};
loadProvidersAndModels = globalThis.loadProvidersAndModels;
globalThis.loadPermissions = async () => {};
loadPermissions = globalThis.loadPermissions;
globalThis.loadQuestions = async () => {};
loadQuestions = globalThis.loadQuestions;
globalThis.refreshCoordinatorChatInbox = async () => {};
refreshCoordinatorChatInbox = globalThis.refreshCoordinatorChatInbox;

function __text(el) { return el ? String(el.textContent || "") : ""; }
function __count(haystack, needle) { return String(haystack || "").split(needle).length - 1; }
function __walk(el, out) {
  (el.children || []).forEach((c) => { out.push(c); __walk(c, out); });
  return out;
}
function __descendants(el) { return el ? __walk(el, []) : []; }
function __hasEnter(el) {
  if (!el) return false;
  const all = [el].concat(__descendants(el));
  return all.some((e) => /(^|\s)(msg-enter|chat-enter)(\s|$)/.test(String(e.className || "")));
}
function __childByKey(container, key) {
  return container.children.find((c) => c.dataset && c.dataset.chatKey === key) || null;
}
function __msg(id, kind, created, text, partId) {
  return { id, type: kind, role: kind, time: { created }, content: [{ id: partId || ("p_" + id), type: "text", text }] };
}
function __resetIds(ids) {
  for (const id of ids) delete __byId[id];
}
function __clearStreamState() {
  seenMsgIds.clear();
  __timers.length = 0;
  sessionChatNextCursor = null;
  sessionChatCursorUrl = null;
  sessionChatLoadingOlder = false;
  sessionChatQueue = [];
  pendingSessionAttachments = [];
  pendingChatAttachments = [];
  coordinatorChatQueue = [];
}

// --- A. Card-session surface ---------------------------------------------

let __sessSnapshot = null;
let __sessPost = null;

function __sessBody() { return document.getElementById("session-viewer-body"); }
function __isOpt(el) {
  return !!el && typeof el.hasAttribute === "function" && el.hasAttribute("data-chat-optimistic");
}
function __resetSession(oldMsg) {
  __resetIds([
    "session-viewer-body", "session-viewer", "session-chat-input",
    "session-viewer-session-id", "session-viewer-agent-model",
    "session-viewer-title", "session-viewer-status", "session-chat-typing",
    "session-streaming-indicator", "session-chat-send-btn",
    "session-chat-stop-btn", "session-chat-waiting-note",
    "session-permissions", "session-inline-questions",
    "session-viewer-nav", "session-viewer-back-btn",
    "session-viewer-nav-title", "session-chat-backdrop",
    "session-jump-latest", "session-viewer-jump-latest",
    "session-chat-queue", "session-chat-attach-chips", "app-message",
  ]);
  const body = __sessBody();
  body.scrollTop = 100; body.scrollHeight = 1000; body.clientHeight = 100;
  document.getElementById("session-viewer").hidden = false;
  currentCard = { id: "card1", session_id: "ses1" };
  sessionChatSendInFlight = false;
  sessionChatSendDepth = 0;
  sessionChatRunning = false;
  coordinatorChatSendInFlight = false;
  sessionTranscriptMessages = [oldMsg];
  sessionStreamState = chatStreamStateInit("e1", "ses1");
  lastSessionCardId = "card1";
  viewedSessionId = null;
  viewedSessionCardId = null;
  __clearStreamState();
}
function __sessCapture(body, oldNodeBefore, helloText) {
  const txt = __text(body);
  return {
    optPresent: __descendants(body).some(__isOpt),
    helloCount: __count(txt, helloText),
    oldSame: oldNodeBefore !== null && oldNodeBefore === __childByKey(body, "s:m_sess_old"),
    scrollTop: body.scrollTop,
  };
}

async function scenarioCardSessionNoFlash() {
  const HELLO = "HELLO SESSION USER TEXT";
  const oldMsg = __msg("m_sess_old", "assistant", 1000, "OLD TEXT", "p_sess_old");
  __resetSession(oldMsg);
  const body = __sessBody();
  renderSessionTranscript([oldMsg], body, currentCard);
  const oldNodeBefore = __childByKey(body, "s:m_sess_old");
  body.scrollTop = 100; body.scrollHeight = 1000; body.clientHeight = 100;
  __sessSnapshot = [oldMsg];
  __sessPost = __deferred();
  fetchJson = async (url) => {
    const u = String(url);
    if (u.includes("/session-prompt")) return __sessPost.promise;
    if (u.includes("/session-permissions")) return [];
    if (u.includes("/api/opencode/questions")) return [];
    if (u.includes("/api/cards/card1/messages")) return __sessSnapshot;
    if (u.includes("/session-info")) return {};
    throw new Error("unexpected fetchJson url: " + u);
  };
  globalThis.fetchJson = fetchJson;

  // 1. Send starts; POST deferred. Optimistic bubble must be visible now.
  const sendP = sendSessionChatWith(HELLO, [], "card1", true);
  await __flushMicro(40);
  const frameAppend = __sessCapture(body, oldNodeBefore, HELLO);

  // 2. Poll while the send is still in flight, snapshot has no echo yet.
  const pollP = loadSessionMessages("card1");
  await pollP;
  await __flushMicro(10);
  const framePollInFlight = __sessCapture(body, oldNodeBefore, HELLO);

  // POST resolves; the send's own reload still sees the stale snapshot.
  __sessPost.resolve({});
  await sendP;
  await __flushMicro(10);
  const frameAfterSend = __sessCapture(body, oldNodeBefore, HELLO);

  // 3. In-flight flag has settled; another poll against the same stale
  // snapshot (no echo yet) must NOT vanish the optimistic bubble.
  await loadSessionMessages("card1");
  await __flushMicro(5);
  const frameSettledStale = __sessCapture(body, oldNodeBefore, HELLO);

  // 4. The durable echo (+ reply) finally arrives.
  const userEcho = __msg("m_sess_user1", "user", 2000, HELLO, "p_sess_user1");
  const reply = __msg("m_sess_reply1", "assistant", 3000, "DONE SESSION REPLY", "p_sess_reply1");
  __sessSnapshot = [oldMsg, userEcho, reply];
  await loadSessionMessages("card1");
  await __flushMicro(5);
  await __runTimers();
  const finalText = __text(body);
  const userNode = body.children.find(
    (c) => __text(c).includes(HELLO) && !__isOpt(c)
  ) || null;
  const iOld = finalText.indexOf("OLD TEXT");
  const iHello = finalText.indexOf(HELLO);
  const iReply = finalText.indexOf("DONE SESSION REPLY");
  return {
    oldNodeCaptured: oldNodeBefore !== null,
    optPresentAppend: frameAppend.optPresent,
    helloCountAppend: frameAppend.helloCount,
    oldSameAppend: frameAppend.oldSame,
    scrollAppend: frameAppend.scrollTop,
    optPresentPollInFlight: framePollInFlight.optPresent,
    helloCountPollInFlight: framePollInFlight.helloCount,
    oldSamePollInFlight: framePollInFlight.oldSame,
    scrollPollInFlight: framePollInFlight.scrollTop,
    optPresentAfterSend: frameAfterSend.optPresent,
    helloCountAfterSend: frameAfterSend.helloCount,
    optPresentSettledStale: frameSettledStale.optPresent,
    helloCountSettledStale: frameSettledStale.helloCount,
    oldSameSettledStale: frameSettledStale.oldSame,
    scrollSettledStale: frameSettledStale.scrollTop,
    optPresentFinal: __descendants(body).some(__isOpt),
    helloCountFinal: __count(finalText, HELLO),
    replyCountFinal: __count(finalText, "DONE SESSION REPLY"),
    echoHasEnterFinal: __hasEnter(userNode),
    echoKeyFinal: userNode ? String(userNode.dataset.chatKey || "") : "",
    oldSameFinal: oldNodeBefore !== null && oldNodeBefore === __childByKey(body, "s:m_sess_old"),
    orderOkFinal: iOld >= 0 && iHello > iOld && iReply > iHello,
    scrollFinal: body.scrollTop,
    textFinal: finalText.replace(/\s+/g, " ").trim(),
  };
}

// --- B. Coordinator chat surface ------------------------------------------

let __coordMessagesData = null;
let __coordSnapshot = null;
let __coordTranscriptDeferred = null;
let __coordUseDeferred = false;

function __coordList() { return document.getElementById("coordinator-chat-messages"); }
function __resetCoordinator(oldMsg) {
  __resetIds([
    "coordinator-chat-messages", "session-viewer", "coordinator-chat-input",
    "coordinator-chat-status", "coordinator-chat-interrupt-btn",
    "coordinator-chat-send-btn", "coordinator-chat-session-select",
    "coordinator-chat-queue", "chat-attach-chips",
    "coordinator-chat-activity", "coordinator-chat-jump-latest",
    "chat-variant-input", "app-message", "session-viewer-body",
  ]);
  const list = __coordList();
  list.scrollTop = 100; list.scrollHeight = 1000; list.clientHeight = 100;
  document.getElementById("session-viewer").hidden = true;
  currentProjectId = "p1";
  isAllProjectsView = false;
  coordinatorChatGeneration = 0;
  coordinatorTranscriptMessages = [oldMsg];
  coordinatorUpstreamSessionId = "ses1";
  coordinatorStreamState = chatStreamStateInit("e1", "ses1");
  coordinatorStreamState = chatStreamStateResync(coordinatorStreamState, 4);
  coordinatorChatSendInFlight = false;
  coordinatorChatPendingTurn = false;
  coordinatorChatPendingTurnId = null;
  coordinatorChatSessions = [];
  activeCoordinatorSessionId = "c1";
  currentCard = null;
  viewedSessionId = null;
  viewedSessionCardId = null;
  sessionChatSendInFlight = false;
  __clearStreamState();
}
function __coordCapture(list, oldNodeBefore, helloText) {
  const txt = __text(list);
  return {
    optPresent: !!list.querySelector(":scope > .coordinator-chat-optimistic"),
    helloCount: __count(txt, helloText),
    oldSame: oldNodeBefore !== null && oldNodeBefore === __childByKey(list, "s:m_coord_old"),
    scrollTop: list.scrollTop,
  };
}

async function scenarioCoordinatorNoFlash() {
  const HELLO = "HELLO COORDINATOR USER TEXT";
  const LIVE = "LIVE REPLY TEXT";
  const oldMsg = __msg("m_coord_old", "assistant", 1000, "OLD TEXT", "p_coord_old");
  __resetCoordinator(oldMsg);
  const list = __coordList();
  renderSessionTranscript([oldMsg], list, { session_id: "ses1" });
  const oldNodeBefore = __childByKey(list, "s:m_coord_old");
  list.scrollTop = 100; list.scrollHeight = 1000; list.clientHeight = 100;
  __coordMessagesData = {
    session_id: "ses1", messages: [], sessions: [],
    active_coordinator_session_id: "c1", coordinator_session_id: "c1", turns: [],
  };
  __coordTranscriptDeferred = __deferred();
  __coordSnapshot = null;
  __coordUseDeferred = true;
  fetchJson = async (url) => {
    const u = String(url);
    if (u.includes("/coordinator-chat/transcript")) {
      return __coordUseDeferred ? __coordTranscriptDeferred.promise : __coordSnapshot;
    }
    if (u.includes("/coordinator-chat/messages")) return __coordMessagesData;
    if (u.includes("/coordinator-chat/settings")) return {};
    if (/\/coordinator-chat$/.test(u)) return { turn_id: "turn1", status: "complete", system_context: "" };
    throw new Error("unexpected fetchJson url: " + u);
  };
  globalThis.fetchJson = fetchJson;

  // Send; POST resolves at once, the transcript reload hangs on the deferred.
  const sendP = sendCoordinatorChatMessage(HELLO, [], { projectId: "p1", coordinatorSessionId: "c1" });
  await __flushMicro(40);
  const frameAppend = __coordCapture(list, oldNodeBefore, HELLO);

  // Live partial arriving during the reload: no gap/dup for the bubble.
  handleCoordinatorChatPartial({
    project_id: "p1", coordinator_session_id: "c1",
    messages: [__msg("m_coord_live1", "assistant", 3000, LIVE, "p_coord_live1")],
  });
  await __flushMicro(10);
  const frameLive = __coordCapture(list, oldNodeBefore, HELLO);
  const liveCountLive = __count(__text(list), LIVE);

  // Reload resolves against a stale transcript (no echo yet).
  __coordUseDeferred = false;
  __coordSnapshot = [oldMsg];
  __coordTranscriptDeferred.resolve([oldMsg]);
  await sendP;
  await __flushMicro(10);
  const frameAfterSend = __coordCapture(list, oldNodeBefore, HELLO);

  // A further poll after the send settled, still no echo in snapshot.
  await loadCoordinatorChat("p1");
  await __flushMicro(5);
  const frameSettledStale = __coordCapture(list, oldNodeBefore, HELLO);

  // The durable echo (+ the live reply, now persisted) arrives.
  const userEcho = __msg("m_coord_user1", "user", 2000, HELLO, "p_coord_user1");
  const reply = __msg("m_coord_live1", "assistant", 3000, LIVE, "p_coord_live1");
  __coordSnapshot = [oldMsg, userEcho, reply];
  await loadCoordinatorChat("p1");
  await __flushMicro(5);
  await __runTimers();
  const finalText = __text(list);
  const userNode = list.children.find(
    (c) => __text(c).includes(HELLO) && c.classList && c.classList.contains("sv-user")
  ) || null;
  const iHello = finalText.indexOf(HELLO);
  const iReply = finalText.indexOf(LIVE);
  return {
    oldNodeCaptured: oldNodeBefore !== null,
    optPresentAppend: frameAppend.optPresent,
    helloCountAppend: frameAppend.helloCount,
    oldSameAppend: frameAppend.oldSame,
    scrollAppend: frameAppend.scrollTop,
    optPresentLive: frameLive.optPresent,
    helloCountLive: frameLive.helloCount,
    liveCountLive: liveCountLive,
    oldSameLive: frameLive.oldSame,
    scrollLive: frameLive.scrollTop,
    optPresentAfterSend: frameAfterSend.optPresent,
    helloCountAfterSend: frameAfterSend.helloCount,
    optPresentSettledStale: frameSettledStale.optPresent,
    helloCountSettledStale: frameSettledStale.helloCount,
    oldSameSettledStale: frameSettledStale.oldSame,
    scrollSettledStale: frameSettledStale.scrollTop,
    optPresentFinal: !!list.querySelector(":scope > .coordinator-chat-optimistic"),
    helloCountFinal: __count(finalText, HELLO),
    replyCountFinal: __count(finalText, LIVE),
    echoHasEnterFinal: __hasEnter(userNode),
    echoKeyFinal: userNode ? String(userNode.dataset.chatKey || "") : "",
    oldSameFinal: oldNodeBefore !== null && oldNodeBefore === __childByKey(list, "s:m_coord_old"),
    orderOkFinal: iHello >= 0 && iReply > iHello,
    scrollFinal: list.scrollTop,
    textFinal: finalText.replace(/\s+/g, " ").trim(),
  };
}

// --- C. Card switch: no optimistic leak -----------------------------------

async function scenarioCardSwitchNoLeak() {
  const HELLO = "HELLO SWITCH USER TEXT";
  const oldMsg = __msg("m_switch_old1", "assistant", 1000, "CARD ONE OLD", "p_switch_old1");
  const card2Old = __msg("m_switch_old2", "assistant", 1500, "CARD TWO OLD", "p_switch_old2");
  __resetSession(oldMsg);
  const body = __sessBody();
  renderSessionTranscript([oldMsg], body, currentCard);
  __sessSnapshot = [oldMsg];
  __sessPost = __deferred();
  fetchJson = async (url) => {
    const u = String(url);
    if (u.includes("/session-prompt")) return __sessPost.promise;
    if (u.includes("/session-permissions")) return [];
    if (u.includes("/api/opencode/questions")) return [];
    if (u.includes("/api/cards/card1/messages")) return __sessSnapshot;
    if (u.includes("/api/cards/card2/messages")) return [card2Old];
    if (u.includes("/session-info")) return {};
    throw new Error("unexpected fetchJson url: " + u);
  };
  globalThis.fetchJson = fetchJson;
  const sendP = sendSessionChatWith(HELLO, [], "card1", true);
  await __flushMicro(40);
  const optBeforeSwitch = __descendants(body).some(__isOpt);
  __sessPost.resolve({});
  await sendP;
  await __flushMicro(10);
  const optAfterSend = __descendants(body).some(__isOpt);
  // Switching the open card must drop the previous transcript's optimistic
  // bubble (data-chat-preserve is never removed by the patcher) instead of
  // letting it leak into the new card's transcript.
  currentCard = { id: "card2", session_id: "ses2" };
  await loadSessionMessages("card2");
  await __flushMicro(5);
  const textAfter = __text(body);
  return {
    optBeforeSwitch,
    optAfterSend,
    optAfterSwitch: __descendants(body).some(__isOpt),
    helloCountAfterSwitch: __count(textAfter, HELLO),
    card2Visible: textAfter.includes("CARD TWO OLD"),
  };
}

(async () => {
  await __try("CARD_SESSION_NO_FLASH", scenarioCardSessionNoFlash);
  await __try("COORDINATOR_NO_FLASH", scenarioCoordinatorNoFlash);
  await __try("CARD_SWITCH_NO_LEAK", scenarioCardSwitchNoLeak);
})();
"##;

fn run_harness_once() -> Option<String> {
    let app_js_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let app_js = std::fs::read_to_string(&app_js_path)
        .unwrap_or_else(|e| panic!("static/app.js should be readable ({e})"));
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_DRIVER}\n");
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-board-chat-send-no-flash-{}.js",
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
                eprintln!("skipping JS chat-send-no-flash harness: neither `node` nor `gjs` found in PATH");
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the chat-send-no-flash harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the chat-send-no-flash harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

static HARNESS_OUTPUT: OnceLock<Option<String>> = OnceLock::new();

fn harness_json(label: &str) -> Option<serde_json::Value> {
    let output = HARNESS_OUTPUT.get_or_init(run_harness_once).as_deref()?;
    let start_marker = format!("===SECTION:{label}===");
    let start = output
        .find(&start_marker)
        .unwrap_or_else(|| panic!("harness output should contain section {label}, got:\n{output}"));
    let rest = &output[start + start_marker.len()..];
    let end = rest.find("===END:").unwrap_or(rest.len());
    let section = rest[..end].trim().to_owned();
    assert!(
        !section.contains("__ERROR__"),
        "chat-send-no-flash harness scenario {label} reported an error:\n{section}\nfull output:\n{output}"
    );
    Some(
        serde_json::from_str(&section).unwrap_or_else(|e| {
            panic!("harness section {label} should emit JSON ({e}):\n{section}")
        }),
    )
}

fn bool_field(value: &serde_json::Value, key: &str) -> Option<bool> {
    value.get(key).and_then(|v| v.as_bool())
}

fn int_field(value: &serde_json::Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|v| v.as_i64())
}

fn str_field<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|v| v.as_str())
}

fn assert_true(value: &serde_json::Value, key: &str, context: &str) {
    assert_eq!(
        bool_field(value, key),
        Some(true),
        "{context}: expected {key}=true, got {} in: {}",
        value
            .get(key)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "<missing>".to_owned()),
        serde_json::to_string(value).unwrap_or_default()
    );
}

#[test]
fn card_session_poll_while_send_in_flight_keeps_optimistic_once_and_identity() {
    let Some(v) = harness_json("CARD_SESSION_NO_FLASH") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "oldNodeCaptured",
        "harness should capture the pre-existing transcript node: {v}",
    );
    assert_true(
        &v,
        "optPresentAppend",
        "card-session optimistic bubble must be present immediately after \
         send starts (single data-chat-optimistic node): {v}",
    );
    assert_eq!(
        int_field(&v, "helloCountAppend"),
        Some(1),
        "sent user text must appear exactly once right after send: {v}"
    );
    assert_true(
        &v,
        "oldSameAppend",
        "existing transcript node must keep DOM identity on send: {v}",
    );
    assert_true(
        &v,
        "optPresentPollInFlight",
        "a poll while the send is in flight (no echo in snapshot yet) must \
         keep the optimistic bubble visible — no vanish/flash: {v}",
    );
    assert_eq!(
        int_field(&v, "helloCountPollInFlight"),
        Some(1),
        "sent text must appear exactly once during the in-flight poll \
         (no duplicate): {v}"
    );
    assert_true(
        &v,
        "oldSamePollInFlight",
        "existing transcript node must keep DOM identity across the \
         in-flight poll: {v}",
    );
}

#[test]
fn card_session_stale_snapshot_after_send_settles_keeps_optimistic_and_scroll() {
    let Some(v) = harness_json("CARD_SESSION_NO_FLASH") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "optPresentAfterSend",
        "optimistic bubble must survive the send's own reload (stale \
         snapshot, still in flight during that load): {v}",
    );
    assert_true(
        &v,
        "optPresentSettledStale",
        "after the send in-flight flag settles, a poll against a stale \
         snapshot with no echo yet must still keep the optimistic bubble \
         visible — removing it here is the reported vanish/blink (the \
         echo later inserts/fades): {v}",
    );
    assert_eq!(
        int_field(&v, "helloCountSettledStale"),
        Some(1),
        "sent text must still be visible exactly once after the settled \
         stale poll (no vanish, no duplicate): {v}"
    );
    assert_true(
        &v,
        "oldSameSettledStale",
        "existing transcript node must keep DOM identity across the \
         settled stale poll: {v}",
    );
    assert_eq!(
        int_field(&v, "scrollAppend"),
        Some(100),
        "appending the optimistic bubble must not unconditionally scroll \
         to bottom when the user is not near the bottom (scrollTop was \
         100 with scrollHeight 1000 / clientHeight 100): {v}"
    );
    assert_eq!(
        int_field(&v, "scrollSettledStale"),
        Some(100),
        "the settled stale poll must not reset scrollTop for a user \
         reading history: {v}"
    );
}

#[test]
fn card_session_durable_echo_replaces_optimistic_once_without_enter_or_scroll_jump() {
    let Some(v) = harness_json("CARD_SESSION_NO_FLASH") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_eq!(
        int_field(&v, "helloCountFinal"),
        Some(1),
        "durable user echo must render the sent text exactly once: {v}"
    );
    assert_eq!(
        int_field(&v, "replyCountFinal"),
        Some(1),
        "the assistant reply must render exactly once: {v}"
    );
    assert_eq!(
        str_field(&v, "echoKeyFinal"),
        Some("s:m_sess_user1"),
        "the surviving user node must be the durable echo, not the \
         optimistic bubble: {v}"
    );
    assert_eq!(
        bool_field(&v, "optPresentFinal"),
        Some(false),
        "optimistic bubble must be superseded once the durable echo \
         renders: {v}"
    );
    assert_eq!(
        bool_field(&v, "echoHasEnterFinal"),
        Some(false),
        "the card-session durable echo must not replay msg-enter / \
         chat-enter (on the node or its descendants) — its text was \
         already on screen as the optimistic bubble, so a second fade \
         reads as a blink: {v}"
    );
    assert_true(
        &v,
        "oldSameFinal",
        "unchanged existing node must keep DOM identity when the echo \
         reconciles: {v}",
    );
    assert_true(
        &v,
        "orderOkFinal",
        "ordering must be old < user echo < reply after reconciliation: {v}",
    );
    assert_eq!(
        int_field(&v, "scrollFinal"),
        Some(100),
        "scrollTop must stay 100 (not near bottom) across send/reconcile \
         — no unconditional scroll-to-bottom/reset: {v}"
    );
}

#[test]
fn coordinator_send_keeps_optimistic_through_reload_live_partial_and_stale_poll() {
    let Some(v) = harness_json("COORDINATOR_NO_FLASH") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "oldNodeCaptured",
        "harness should capture the pre-existing coordinator transcript node: {v}",
    );
    assert_true(
        &v,
        "optPresentAppend",
        "coordinator optimistic bubble must be present immediately after \
         send starts: {v}",
    );
    assert_eq!(
        int_field(&v, "helloCountAppend"),
        Some(1),
        "sent user text must appear exactly once right after coordinator \
         send: {v}"
    );
    assert_true(
        &v,
        "optPresentLive",
        "optimistic bubble must remain while the post-send reload is in \
         flight and a live partial arrives (no gap): {v}",
    );
    assert_eq!(
        int_field(&v, "liveCountLive"),
        Some(1),
        "live partial reply must render exactly once during the reload: {v}"
    );
    assert_true(
        &v,
        "optPresentAfterSend",
        "optimistic bubble must survive the post-send reload resolving \
         against a stale transcript with no echo yet: {v}",
    );
    assert_true(
        &v,
        "optPresentSettledStale",
        "a poll after the coordinator send settled, against a stale \
         snapshot with no echo yet, must keep the optimistic bubble: {v}",
    );
    assert_eq!(
        int_field(&v, "helloCountSettledStale"),
        Some(1),
        "sent text must appear exactly once after the settled stale \
         coordinator poll (no vanish/duplicate): {v}"
    );
    assert_true(
        &v,
        "oldSameSettledStale",
        "unchanged coordinator node must keep DOM identity across \
         send/reload/stale poll: {v}",
    );
    assert_eq!(
        int_field(&v, "scrollSettledStale"),
        Some(100),
        "coordinator scrollTop must stay 100 (not near bottom) across \
         send/reconcile: {v}"
    );
}

#[test]
fn coordinator_durable_echo_replaces_optimistic_once_without_enter_identity_order_or_scroll() {
    let Some(v) = harness_json("COORDINATOR_NO_FLASH") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_eq!(
        int_field(&v, "helloCountFinal"),
        Some(1),
        "durable coordinator user echo must render exactly once: {v}"
    );
    assert_eq!(
        int_field(&v, "replyCountFinal"),
        Some(1),
        "persisted reply must render exactly once: {v}"
    );
    assert_eq!(
        bool_field(&v, "optPresentFinal"),
        Some(false),
        "optimistic bubble must be superseded once the durable echo \
         renders: {v}"
    );
    assert_eq!(
        bool_field(&v, "echoHasEnterFinal"),
        Some(false),
        "coordinator durable echo must not replay msg-enter / chat-enter \
         (node or descendants): {v}"
    );
    assert_true(
        &v,
        "oldSameFinal",
        "unchanged coordinator node must keep DOM identity when the echo \
         reconciles: {v}",
    );
    assert_true(
        &v,
        "orderOkFinal",
        "ordering must be user echo < reply after reconciliation: {v}",
    );
    assert_eq!(
        int_field(&v, "scrollFinal"),
        Some(100),
        "coordinator scrollTop must stay 100 across send/reconcile: {v}"
    );
    assert_eq!(
        str_field(&v, "echoKeyFinal"),
        Some("s:m_coord_user1"),
        "the surviving coordinator user node must be the durable echo, \
         not the optimistic bubble: {v}"
    );
}

#[test]
fn card_switch_does_not_leak_optimistic_bubble_into_another_transcript() {
    let Some(v) = harness_json("CARD_SWITCH_NO_LEAK") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "optBeforeSwitch",
        "harness precondition: the optimistic bubble is on screen before \
         the switch: {v}",
    );
    assert_true(
        &v,
        "optAfterSend",
        "harness precondition: the optimistic bubble survives its stale \
         post-send reload: {v}",
    );
    assert_eq!(
        bool_field(&v, "optAfterSwitch"),
        Some(false),
        "switching the open card must drop the previous card's optimistic \
         bubble instead of leaking it into the new transcript: {v}"
    );
    assert_eq!(
        int_field(&v, "helloCountAfterSwitch"),
        Some(0),
        "the previous card's sent text must not appear in the newly opened \
         card's transcript: {v}"
    );
    assert_true(
        &v,
        "card2Visible",
        "the newly opened card's own transcript must render: {v}",
    );
}

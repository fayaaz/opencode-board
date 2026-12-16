//! RED-phase regression tests: coordinator-chat recent messages must not
//! disappear / flash / reorder during live updates and transcript reloads.
//!
//! Behaviour under test (all inside the real `static/app.js`):
//!
//! 1. `loadCoordinatorChat` must not remove the live-transcript holder
//!    (streamed `chat_partial` messages) *before* the transcript fetch
//!    resolves — that leaves a blank/flash frame and, when the fetched
//!    snapshot is stale, permanently vanishes the latest message. The
//!    holder may only be superseded synchronously by the render that
//!    replaces it.
//! 2. A completed send (`sendCoordinatorChatMessage`) must keep the
//!    optimistic user bubble + provisional UI on screen until the reload
//!    that renders the persisted echo finishes; the bubble is then
//!    replaced exactly once (no gap, no duplicate).
//! 3. A `session_event` arriving while a transcript fetch is in flight
//!    must survive the refresh *in stable chronological order* — a live
//!    message that arrived between the snapshot's neighbours must not be
//!    appended after newer fetched messages.
//! 4. When the upstream session actually changes mid-load, live events
//!    for the *new* session arriving during the transcript fetch must
//!    survive (the watermark/baseline must be recaptured for the new
//!    session instead of discarding its arrivals as a stale epoch).
//! 5. A finalizing `chat_message` for a pending turn must not clear the
//!    provisional/optimistic/live UI before its reload renders the
//!    persisted turn.
//! 6. The durable echo of a just-sent message must not replay its enter
//!    animation (its text was already visible as the optimistic bubble),
//!    unchanged messages must be reused, and the scroll position must stay
//!    put for a user reading history.
//!
//! Harness: `Config::for_test` + `build_app` driven with
//! `tower::ServiceExt::oneshot` for the served `/app.js`, plus a node/gjs
//! DOM-stub harness (patterns from `tests/chat_reload_race.rs` and
//! `tests/chat_optimistic_transcript_preserve.rs`) that executes the real
//! `loadCoordinatorChat`, `handleCoordinatorChatPartial`,
//! `handleCoordinatorChatMessageEvent`, `handleSessionStreamEvent`,
//! `sendCoordinatorChatMessage`, `renderSessionTranscript` and
//! `patchChatMessageList` against controllable deferred fetches and a
//! manually flushed timer registry. No timers/network at runtime.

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
        "opencode-board-coordinator-chat-live-flash-{}.sqlite",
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

/// The served assets carry the live-reconciliation entry points this file
/// exercises behaviourally below.
#[tokio::test]
async fn served_app_js_contains_live_reconciliation_entry_points() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    for needle in [
        "async function loadCoordinatorChat(projectId)",
        "function handleCoordinatorChatPartial(data)",
        "function handleCoordinatorChatMessageEvent(data)",
        "function sendCoordinatorChatMessage(message, files, target)",
        "function handleSessionStreamEvent(data)",
        "function mergeChatLiveArrivals(fetched, liveMessages, watermark, state)",
        "function renderSessionTranscript(messages, container, card)",
        "function patchChatMessageList(container, desiredNodes, options)",
        "coordinator-chat-live-transcript",
    ] {
        assert!(
            js.contains(needle),
            "served /app.js should contain {needle:?} (live coordinator-chat reconciliation entry point)"
        );
    }
}

// ---------------------------------------------------------------------------
// JS harness: rich-enough FakeEl for the real renderers + deferred fetches.
// ---------------------------------------------------------------------------

const HARNESS_STUB: &str = r##"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
const __timers = [];
let __nextTimerId = 1;
globalThis.setTimeout = (fn, ms) => { const id = __nextTimerId++; __timers.push({ id, fn, ms }); return id; };
globalThis.clearTimeout = (id) => { const i = __timers.findIndex((t) => t.id === id); if (i >= 0) __timers.splice(i, 1); };
globalThis.setInterval = () => __nextTimerId++;
globalThis.clearInterval = () => {};
globalThis.requestAnimationFrame = () => 1;
globalThis.cancelAnimationFrame = () => {};
function __stripTags(html) {
  return String(html || "")
    .replace(/<[^>]*>/g, " ")
    .replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'").replace(/&amp;/g, "&");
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
    this._firstChild = null;
    this.parentNode = null;
    this.id = "";
    this.hidden = false;
    this.value = "";
    this.checked = false;
    this.disabled = false;
    this.title = "";
    this.type = "";
    this.open = false;
    this.scrollTop = 0;
    this.scrollHeight = 1000;
    this.clientHeight = 100;
    const self = this;
    const setOf = () => new Set(self._className.split(/\s+/).filter(Boolean));
    this.classList = {
      add: (...cs) => { const s = setOf(); cs.forEach((c) => s.add(c)); self._className = [...s].join(" "); },
      remove: (...cs) => { const s = setOf(); cs.forEach((c) => s.delete(c)); self._className = [...s].join(" "); },
      toggle: (c, force) => { const s = setOf(); if (force === true) s.add(c); else if (force === false) s.delete(c); else if (s.has(c)) s.delete(c); else s.add(c); self._className = [...s].join(" "); return s.has(c); },
      contains: (c) => setOf().has(c),
    };
  }
  get className() { return this._className; }
  set className(v) { this._className = String(v || ""); }
  get textContent() { return this._text + this.children.map((c) => c.textContent).join(""); }
  set textContent(v) {
    this._text = String(v == null ? "" : v);
    this.children.forEach((c) => { c.parentNode = null; });
    this.children = [];
  }
  get innerHTML() { return this._html; }
  set innerHTML(v) {
    this._html = String(v == null ? "" : v);
    this._firstChild = null;
    this.children.forEach((c) => { c.parentNode = null; });
    this.children = [];
    this._text = __stripTags(this._html);
  }
  get firstElementChild() {
    if (!this._html) return null;
    if (this._firstChild) return this._firstChild;
    const tagMatch = this._html.match(/<([a-zA-Z][\w-]*)/);
    if (!tagMatch) return null;
    const el = new FakeEl(tagMatch[1]);
    el._html = this._html;
    el._text = __stripTags(this._html);
    const classMatch = this._html.match(/class="([^"]*)"/);
    if (classMatch) el.className = classMatch[1];
    this._firstChild = el;
    return el;
  }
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
  appendChild(child) {
    if (child && child.parentNode) child.remove();
    if (child) child.parentNode = this;
    this.children.push(child);
    return child;
  }
  append(...nodes) { nodes.forEach((n) => this.appendChild(n)); }
  prepend(child) {
    if (child && child.parentNode) child.remove();
    if (child) child.parentNode = this;
    this.children.unshift(child);
    return child;
  }
  insertBefore(node, ref) {
    if (node && node.parentNode) node.remove();
    if (node) node.parentNode = this;
    if (!ref) { this.children.push(node); return node; }
    const i = this.children.indexOf(ref);
    if (i < 0) this.children.push(node);
    else this.children.splice(i, 0, node);
    return node;
  }
  removeChild(child) {
    this.children = this.children.filter((x) => x !== child);
    if (child) child.parentNode = null;
    return child;
  }
  replaceChild(next, prev) {
    const i = this.children.indexOf(prev);
    if (next && next.parentNode) next.remove();
    if (i >= 0) { this.children[i] = next; if (next) next.parentNode = this; }
    else this.appendChild(next);
    if (prev) prev.parentNode = null;
    return prev;
  }
  after(node) { if (this.parentNode) this.parentNode.insertBefore(node, this.nextSibling); }
  before(node) { if (this.parentNode) this.parentNode.insertBefore(node, this); }
  remove() {
    if (this.parentNode) {
      const i = this.parentNode.children.indexOf(this);
      if (i >= 0) this.parentNode.children.splice(i, 1);
      this.parentNode = null;
    }
  }
  setAttribute(k, v) {
    this._attrs[k] = String(v);
    if (k === "class") this.className = String(v);
    if (k === "id") this.id = String(v);
  }
  getAttribute(k) { return k in this._attrs ? this._attrs[k] : null; }
  hasAttribute(k) { return k in this._attrs; }
  removeAttribute(k) { delete this._attrs[k]; }
  addEventListener() {}
  removeEventListener() {}
  focus() {}
  click() {}
  select() {}
  scrollIntoView() {}
  normalize() {}
  _walk(out) { for (const c of this.children) { out.push(c); c._walk(out); } return out; }
  _matches(part) {
    const s = String(part || "").trim();
    if (!s) return false;
    if (s.startsWith("[")) {
      const name = s.replace(/^\[/, "").split(/[\]= ]/)[0];
      return this.hasAttribute(name);
    }
    if (/[\s>+~]/.test(s)) return false;
    const m = s.match(/^([a-zA-Z][\w-]*)?((?:\.[\w-]+)*)$/);
    if (!m) return false;
    if (m[1] && this.tagName !== m[1].toUpperCase()) return false;
    const classes = (m[2] || "").split(".").filter(Boolean);
    return classes.every((c) => this.classList.contains(c));
  }
  querySelectorAll(sel) {
    const out = [];
    for (const rawPart of String(sel).split(",")) {
      let part = rawPart.trim();
      let direct = false;
      if (part.startsWith(":scope >")) { direct = true; part = part.slice(":scope >".length).trim(); }
      else if (part.startsWith(":scope")) { part = part.slice(":scope".length).trim(); }
      if (!part) continue;
      const candidates = direct ? this.children.slice() : this._walk([]);
      for (const c of candidates) {
        if (c._matches(part) && !out.includes(c)) out.push(c);
      }
    }
    return out;
  }
  querySelector(sel) { const r = this.querySelectorAll(sel); return r.length ? r[0] : null; }
  closest(sel) {
    let el = this;
    while (el) { if (el._matches(String(sel).split(",")[0])) return el; el = el.parentNode; }
    return null;
  }
}
const __byId = new Map();
function __getEl(id) {
  if (!__byId.has(id)) {
    const el = new FakeEl("div");
    el.id = id;
    if (id === "session-viewer") el.hidden = true;
    __byId.set(id, el);
  }
  return __byId.get(id);
}
globalThis.document = {
  createElement: (t) => new FakeEl(t),
  createTextNode: (t) => { const el = new FakeEl("#text"); el._text = String(t == null ? "" : t); return el; },
  createDocumentFragment: () => new FakeEl("#fragment"),
  getElementById: (id) => __getEl(id),
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  body: new FakeEl("body"),
  activeElement: null,
};
try { globalThis.window = globalThis; } catch (e) {}
try { if (!globalThis.navigator) globalThis.navigator = { userAgent: "harness" }; } catch (e) {}
try { globalThis.location = { href: "http://127.0.0.1/", host: "127.0.0.1", protocol: "http:", search: "", pathname: "/" }; } catch (e) {}
globalThis.fetch = async () => { throw new Error("no fetch in harness"); };
globalThis.WebSocket = function () { this.readyState = 0; this.close = () => {}; };
globalThis.WebSocket.OPEN = 1;
globalThis.WebSocket.CONNECTING = 0;
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { this.observe = () => {}; this.disconnect = () => {}; };
globalThis.IntersectionObserver = function () { this.observe = () => {}; this.disconnect = () => {}; };
"##;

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

function __list() { return document.getElementById("coordinator-chat-messages"); }
function __text(el) { return el ? String(el.textContent || "") : ""; }
function __count(haystack, needle) { return String(haystack || "").split(needle).length - 1; }
function __childByKey(key) {
  return __list().children.find((c) => c.dataset && c.dataset.chatKey === key) || null;
}
function __msg(id, kind, created, text, partId) {
  return { id, type: kind, role: kind, time: { created }, content: [{ id: partId || ("p_" + id), type: "text", text }] };
}
function __resetCoordinator(opts) {
  const o = opts || {};
  __byId.delete("coordinator-chat-messages");
  const el = __list();
  el.scrollTop = 900; el.scrollHeight = 1000; el.clientHeight = 100;
  document.getElementById("session-viewer").hidden = true;
  currentProjectId = "p1";
  isAllProjectsView = false;
  coordinatorChatGeneration = 0;
  coordinatorTranscriptMessages = o.transcript || [];
  coordinatorUpstreamSessionId = o.sessionId || "ses1";
  coordinatorStreamState = chatStreamStateInit("e1", coordinatorUpstreamSessionId);
  if (o.seq) coordinatorStreamState = chatStreamStateResync(coordinatorStreamState, o.seq);
  coordinatorChatReloadTimer = null;
  coordinatorChatSendInFlight = false;
  coordinatorChatPendingTurn = false;
  coordinatorChatPendingTurnId = null;
  coordinatorChatQueue = [];
  coordinatorChatSessions = [];
  activeCoordinatorSessionId = o.activeSessionId || "c1";
  coordinatorChatInboxItems = [];
  currentCard = null;
  viewedSessionId = null;
  viewedSessionCardId = null;
  __timers.length = 0;
  fetchJson = async () => { throw new Error("fetchJson not stubbed in this scenario"); };
  globalThis.fetchJson = fetchJson;
}
function __stubFetch(messagesData, transcriptDeferred, transcriptValue) {
  fetchJson = async (url) => {
    const u = String(url);
    if (u.includes("/coordinator-chat/messages")) return messagesData;
    if (u.includes("/coordinator-chat/transcript")) {
      return transcriptDeferred ? transcriptDeferred.promise : transcriptValue;
    }
    if (u.includes("/coordinator-chat/settings")) return {};
    throw new Error("unexpected fetchJson url: " + u);
  };
  globalThis.fetchJson = fetchJson;
}

// 1. Live holder must survive until the transcript render replaces it.
async function scenarioHolderNoFlash() {
  __resetCoordinator({ sessionId: "ses1", seq: 4, transcript: [__msg("m_old", "assistant", 1000, "OLD TEXT", "p_old")] });
  renderSessionTranscript(coordinatorTranscriptMessages, __list(), { session_id: "ses1" });
  const oldNodeBefore = __childByKey("s:m_old");
  handleCoordinatorChatPartial({
    project_id: "p1", coordinator_session_id: "c1",
    messages: [__msg("m_live_partial", "assistant", 2000, "LIVE PARTIAL TEXT", "p_live_partial")],
  });
  const d = __deferred();
  __stubFetch(
    { session_id: "ses1", messages: [], sessions: [], active_coordinator_session_id: "c1", coordinator_session_id: "c1", turns: [] },
    d, null
  );
  const loadP = loadCoordinatorChat("p1");
  await __flushMicro(20);
  const midHolder = __list().querySelector(":scope > .coordinator-chat-live-transcript");
  const midText = __text(__list());
  const mid = {
    holderPresentMid: !!midHolder,
    liveTextMid: midText.includes("LIVE PARTIAL TEXT"),
    oldTextMid: midText.includes("OLD TEXT"),
    listNonEmptyMid: __list().children.length > 0 && midText.trim() !== "",
  };
  d.resolve([
    __msg("m_old", "assistant", 1000, "OLD TEXT", "p_old"),
    __msg("m_live_partial", "assistant", 2000, "LIVE PARTIAL TEXT", "p_live_partial"),
  ]);
  await loadP;
  await __flushMicro(5);
  const finalText = __text(__list());
  return {
    holderPresentMid: mid.holderPresentMid,
    liveTextMid: mid.liveTextMid,
    oldTextMid: mid.oldTextMid,
    listNonEmptyMid: mid.listNonEmptyMid,
    holderPresentFinal: !!__list().querySelector(":scope > .coordinator-chat-live-transcript"),
    liveCountFinal: __count(finalText, "LIVE PARTIAL TEXT"),
    oldNodeSameObject: oldNodeBefore !== null && oldNodeBefore === __childByKey("s:m_old"),
    transcriptIds: coordinatorTranscriptMessages.map((m) => m && m.id),
    textFinal: finalText.replace(/\s+/g, " ").trim(),
  };
}

// 2. Optimistic bubble stays until the persisted echo renders (send path).
async function scenarioSendKeepsOptimistic() {
  __resetCoordinator({ sessionId: "ses1", seq: 4, transcript: [__msg("m_old", "assistant", 1000, "OLD TEXT", "p_old")] });
  renderSessionTranscript(coordinatorTranscriptMessages, __list(), { session_id: "ses1" });
  const d = __deferred();
  fetchJson = async (url) => {
    const u = String(url);
    if (u.includes("/coordinator-chat/messages")) {
      return {
        session_id: "ses1",
        messages: [
          { id: "st-u", role: "user", body: "HELLO COORDINATOR", created_at: "t1" },
          { id: "st-a", role: "coordinator", body: "DONE REPLY", created_at: "t2" },
        ],
        sessions: [], active_coordinator_session_id: "c1", coordinator_session_id: "c1", turns: [],
      };
    }
    if (u.includes("/coordinator-chat/transcript")) return d.promise;
    if (u.includes("/coordinator-chat/settings")) return {};
    if (/\/coordinator-chat$/.test(u)) return { turn_id: "turn1", status: "complete", system_context: "" };
    throw new Error("unexpected fetchJson url: " + u);
  };
  globalThis.fetchJson = fetchJson;
  const sendP = sendCoordinatorChatMessage("HELLO COORDINATOR", [], { projectId: "p1", coordinatorSessionId: "c1" });
  await __flushMicro(25);
  const midText = __text(__list());
  const mid = {
    optimisticPresentMid: !!__list().querySelector(":scope > .coordinator-chat-optimistic"),
    helloCountMid: __count(midText, "HELLO COORDINATOR"),
    oldTextMid: midText.includes("OLD TEXT"),
  };
  d.resolve([
    __msg("m_user1", "user", 1000, "HELLO COORDINATOR", "pu1"),
    __msg("m_reply1", "assistant", 2000, "DONE REPLY", "pa1"),
  ]);
  await sendP;
  await __flushMicro(5);
  await __runTimers();
  const finalText = __text(__list());
  return {
    optimisticPresentMid: mid.optimisticPresentMid,
    helloCountMid: mid.helloCountMid,
    oldTextMid: mid.oldTextMid,
    helloCountFinal: __count(finalText, "HELLO COORDINATOR"),
    doneCountFinal: __count(finalText, "DONE REPLY"),
    optimisticPresentFinal: !!__list().querySelector(":scope > .coordinator-chat-optimistic"),
    helloBeforeDoneFinal: finalText.indexOf("HELLO COORDINATOR") >= 0 && finalText.indexOf("HELLO COORDINATOR") < finalText.indexOf("DONE REPLY"),
    textFinal: finalText.replace(/\s+/g, " ").trim(),
  };
}

// 3. Live session_event during fetch: preserved, in stable order.
async function scenarioLiveEventOrder() {
  __resetCoordinator({ sessionId: "ses1", seq: 4, transcript: [__msg("m_old", "assistant", 1000, "OLD TEXT", "p_old")] });
  renderSessionTranscript(coordinatorTranscriptMessages, __list(), { session_id: "ses1" });
  const d = __deferred();
  __stubFetch(
    { session_id: "ses1", messages: [], sessions: [], active_coordinator_session_id: "c1", coordinator_session_id: "c1", turns: [] },
    d, null
  );
  const loadP = loadCoordinatorChat("p1");
  await __flushMicro(20);
  handleSessionStreamEvent({
    type: "session_event", epoch: "e1", seq: 5, session_id: "ses1",
    message_id: "m_mid", part_id: "p_mid", part_type: "text",
    part: { id: "p_mid", type: "text", text: "MID LIVE TEXT", messageID: "m_mid" },
    delta: null, status: "responding",
  });
  const midText = __text(__list());
  d.resolve([
    __msg("m_old", "assistant", 1000, "OLD TEXT", "p_old"),
    __msg("m_new", "assistant", 3000, "NEWER FETCHED TEXT", "p_new"),
  ]);
  await loadP;
  await __flushMicro(5);
  const finalText = __text(__list());
  const iOld = finalText.indexOf("OLD TEXT");
  const iMid = finalText.indexOf("MID LIVE TEXT");
  const iNew = finalText.indexOf("NEWER FETCHED TEXT");
  return {
    midLivePresent: midText.includes("MID LIVE TEXT"),
    transcriptIds: coordinatorTranscriptMessages.map((m) => m && m.id),
    oldCountFinal: __count(finalText, "OLD TEXT"),
    midCountFinal: __count(finalText, "MID LIVE TEXT"),
    newCountFinal: __count(finalText, "NEWER FETCHED TEXT"),
    orderOkFinal: iOld >= 0 && iMid > iOld && iNew > iMid,
    indexOld: iOld, indexMid: iMid, indexNew: iNew,
    textFinal: finalText.replace(/\s+/g, " ").trim(),
  };
}

// 4. Session actually changes mid-load: new-session live arrivals survive.
async function scenarioSessionSwitchLiveSurvives() {
  __resetCoordinator({ sessionId: "ses_old", seq: 4, transcript: [__msg("m_old", "assistant", 1000, "OLD SESSION TEXT", "p_old")] });
  renderSessionTranscript(coordinatorTranscriptMessages, __list(), { session_id: "ses_old" });
  const d = __deferred();
  __stubFetch(
    {
      session_id: "ses_new",
      messages: [{ id: "st-new-u", role: "user", body: "NEW USER TEXT", created_at: "t1" }],
      sessions: [{ id: "c2", session_id: "ses_new" }],
      active_coordinator_session_id: "c2", coordinator_session_id: "c2", turns: [],
    },
    d, null
  );
  const loadP = loadCoordinatorChat("p1");
  await __flushMicro(20);
  handleSessionStreamEvent({
    type: "session_event", epoch: "e2", seq: 1, session_id: "ses_new",
    message_id: "m_newlive", part_id: "p_newlive", part_type: "text",
    part: { id: "p_newlive", type: "text", text: "NEW SESSION LIVE TEXT", messageID: "m_newlive" },
    delta: null, status: "responding",
  });
  const midText = __text(__list());
  d.resolve([]);
  await loadP;
  await __flushMicro(5);
  const finalText = __text(__list());
  return {
    midLivePresent: midText.includes("NEW SESSION LIVE TEXT"),
    transcriptIds: coordinatorTranscriptMessages.map((m) => m && m.id),
    streamSessionId: coordinatorStreamState && coordinatorStreamState.sessionId,
    livePresentFinal: finalText.includes("NEW SESSION LIVE TEXT"),
    liveCountFinal: __count(finalText, "NEW SESSION LIVE TEXT"),
    oldSessionTextFinal: finalText.includes("OLD SESSION TEXT"),
    textFinal: finalText.replace(/\s+/g, " ").trim(),
  };
}

// 5. Finalizing chat_message for a pending turn: no provisional wipe/gap.
async function scenarioPendingFinalizeNoFlash() {
  __resetCoordinator({ sessionId: "ses1", seq: 4, transcript: [__msg("m_old", "assistant", 1000, "OLD TEXT", "p_old")] });
  renderSessionTranscript(coordinatorTranscriptMessages, __list(), { session_id: "ses1" });
  coordinatorChatPendingTurn = true;
  coordinatorChatSendInFlight = true;
  coordinatorChatPendingTurnId = "turn:t1";
  appendOptimisticChatMessage("PENDING USER TEXT", "turn:t1");
  handleCoordinatorChatPartial({
    project_id: "p1", coordinator_session_id: "c1",
    messages: [__msg("m_pending_live", "assistant", 2000, "PENDING LIVE TEXT", "p_pending_live")],
  });
  const d = __deferred();
  __stubFetch(
    {
      session_id: "ses1",
      messages: [
        { id: "st-pu", role: "user", body: "PENDING USER TEXT", created_at: "t1" },
        { id: "st-pa", role: "coordinator", body: "FINAL REPLY TEXT", created_at: "t2" },
      ],
      sessions: [], active_coordinator_session_id: "c1", coordinator_session_id: "c1", turns: [],
    },
    d, null
  );
  handleCoordinatorChatMessageEvent({ type: "chat_message", project_id: "p1", session_id: "c1" });
  const timersP = __startTimers();
  await __flushMicro(25);
  const midText = __text(__list());
  const mid = {
    pendingUserPresentMid: midText.includes("PENDING USER TEXT"),
    pendingLivePresentMid: midText.includes("PENDING LIVE TEXT"),
    optimisticPresentMid: !!__list().querySelector(":scope > .coordinator-chat-optimistic"),
  };
  d.resolve([
    __msg("m_puser", "user", 1000, "PENDING USER TEXT", "ppu"),
    __msg("m_pfinal", "assistant", 2000, "FINAL REPLY TEXT", "ppa"),
  ]);
  await timersP;
  await __flushMicro(5);
  const finalText = __text(__list());
  return {
    pendingUserPresentMid: mid.pendingUserPresentMid,
    pendingLivePresentMid: mid.pendingLivePresentMid,
    optimisticPresentMid: mid.optimisticPresentMid,
    pendingUserCountFinal: __count(finalText, "PENDING USER TEXT"),
    finalReplyCountFinal: __count(finalText, "FINAL REPLY TEXT"),
    optimisticPresentFinal: !!__list().querySelector(":scope > .coordinator-chat-optimistic"),
    textFinal: finalText.replace(/\s+/g, " ").trim(),
  };
}

// 6. The durable echo of a sent message must not replay its enter
//    animation: its text was already on screen as the optimistic bubble, so
//    a second fade reads as a blink. Existing nodes must be reused and a
//    user reading history must keep their scroll position.
async function scenarioSendEchoNoEnterReplay() {
  __resetCoordinator({ sessionId: "ses1", seq: 4, transcript: [__msg("m_old", "assistant", 1000, "OLD TEXT", "p_old")] });
  const list = __list();
  list.scrollTop = 100; // far from the bottom: sending must not steal the position
  renderSessionTranscript(coordinatorTranscriptMessages, __list(), { session_id: "ses1" });
  const oldNodeBefore = __childByKey("s:m_old");
  const d = __deferred();
  fetchJson = async (url) => {
    const u = String(url);
    if (u.includes("/coordinator-chat/messages")) {
      return { session_id: "ses1", messages: [], sessions: [], active_coordinator_session_id: "c1", coordinator_session_id: "c1", turns: [] };
    }
    if (u.includes("/coordinator-chat/transcript")) return d.promise;
    if (u.includes("/coordinator-chat/settings")) return {};
    if (/\/coordinator-chat$/.test(u)) return { turn_id: "turn1", status: "complete", system_context: "" };
    throw new Error("unexpected fetchJson url: " + u);
  };
  globalThis.fetchJson = fetchJson;
  const sendP = sendCoordinatorChatMessage("ECHO REPLAY USER TEXT", [], { projectId: "p1", coordinatorSessionId: "c1" });
  await __flushMicro(25);
  const optimisticMid = !!__list().querySelector(":scope > .coordinator-chat-optimistic");
  d.resolve([
    __msg("m_old", "assistant", 1000, "OLD TEXT", "p_old"),
    __msg("m_echo_user1", "user", 1000, "ECHO REPLAY USER TEXT", "peu1"),
    __msg("m_echo_reply1", "assistant", 2000, "DONE REPLY", "pea1"),
  ]);
  await sendP;
  await __flushMicro(5);
  await __runTimers();
  const children = __list().children;
  const userNode = children.find((c) => __text(c).includes("ECHO REPLAY USER TEXT"));
  return {
    optimisticPresentMid: optimisticMid,
    optimisticPresentFinal: !!__list().querySelector(":scope > .coordinator-chat-optimistic"),
    oldNodeSame: oldNodeBefore !== null && oldNodeBefore === __childByKey("s:m_old"),
    userEchoHasEnter: !!userNode && /(^|\s)(msg-enter|chat-enter)(\s|$)/.test(String(userNode.className || "")),
    userEchoCount: __count(__text(__list()), "ECHO REPLAY USER TEXT"),
    scrollTopFinal: __list().scrollTop,
  };
}

(async () => {
  await __try("HOLDER_NO_FLASH", scenarioHolderNoFlash);
  await __try("SEND_KEEPS_OPTIMISTIC", scenarioSendKeepsOptimistic);
  await __try("SEND_ECHO_NO_ENTER_REPLAY", scenarioSendEchoNoEnterReplay);
  await __try("LIVE_EVENT_ORDER", scenarioLiveEventOrder);
  await __try("SESSION_SWITCH_LIVE", scenarioSessionSwitchLiveSurvives);
  await __try("PENDING_FINALIZE_NO_FLASH", scenarioPendingFinalizeNoFlash);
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
    let path: PathBuf =
        std::env::temp_dir().join(format!("opencode-board-live-flash-{}.js", Uuid::new_v4()));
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
                eprintln!("skipping JS live-flash harness: neither `node` nor `gjs` found in PATH");
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the live-flash harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the live-flash harness: {e}"),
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
        "live-flash harness scenario {label} reported an error:\n{section}\nfull output:\n{output}"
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
fn live_holder_survives_transcript_fetch_and_is_superseded_without_duplicate() {
    let Some(v) = harness_json("HOLDER_NO_FLASH") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "holderPresentMid",
        "the live-transcript holder (latest streamed messages) must remain \
         on screen while the transcript fetch is in flight — removing it \
         before the fetch resolves causes the blank/flash frame and loses \
         the latest message when the snapshot is stale",
    );
    assert_true(
        &v,
        "liveTextMid",
        "live partial text must be visible mid-fetch",
    );
    assert_true(
        &v,
        "listNonEmptyMid",
        "transcript list must never be empty mid-fetch",
    );
    assert_eq!(
        v.get("liveCountFinal").and_then(|x| x.as_i64()),
        Some(1),
        "persisted live message must render exactly once after the refresh: {v}"
    );
    assert_true(
        &v,
        "oldNodeSameObject",
        "an unchanged message node must keep its DOM identity across the refresh: {v}",
    );
    assert_eq!(
        bool_field(&v, "holderPresentFinal"),
        Some(false),
        "the superseded live holder must be gone once the full transcript renders (no duplicates): {v}"
    );
}

#[test]
fn send_completion_keeps_optimistic_bubble_until_persisted_echo_renders_once() {
    let Some(v) = harness_json("SEND_KEEPS_OPTIMISTIC") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "optimisticPresentMid",
        "the optimistic user bubble must stay on screen while the \
         post-send reload is in flight — clearing provisional UI before \
         the reload renders the persisted echo makes the user's message \
         vanish/flash",
    );
    assert!(
        v.get("helloCountMid").and_then(|x| x.as_i64()).unwrap_or(0) >= 1,
        "the sent user text must be visible mid-reload (no gap): {v}"
    );
    assert_eq!(
        v.get("helloCountFinal").and_then(|x| x.as_i64()),
        Some(1),
        "persisted user message must replace the optimistic bubble exactly once (no duplicate): {v}"
    );
    assert_eq!(
        bool_field(&v, "optimisticPresentFinal"),
        Some(false),
        "the optimistic bubble must be gone once the persisted echo renders: {v}"
    );
    assert_true(
        &v,
        "helloBeforeDoneFinal",
        "user message must stay before the reply: {v}",
    );
}

#[test]
fn live_event_during_fetch_preserved_in_stable_order_after_refresh() {
    let Some(v) = harness_json("LIVE_EVENT_ORDER") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "midLivePresent",
        "live event must render during the fetch: {v}",
    );
    for (key, needle) in [
        ("oldCountFinal", "OLD TEXT"),
        ("midCountFinal", "MID LIVE TEXT"),
        ("newCountFinal", "NEWER FETCHED TEXT"),
    ] {
        assert_eq!(
            v.get(key).and_then(|x| x.as_i64()),
            Some(1),
            "{needle:?} must survive the refresh exactly once: {v}"
        );
    }
    assert_true(
        &v,
        "orderOkFinal",
        "messages must keep stable chronological order after the refresh \
         (old < live-arrival < newer fetched); a live arrival appended \
         after newer fetched messages reorders the transcript: {v}",
    );
}

#[test]
fn new_session_live_event_during_transcript_fetch_survives_session_switch_reload() {
    let Some(v) = harness_json("SESSION_SWITCH_LIVE") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "midLivePresent",
        "new-session live event must render mid-fetch: {v}",
    );
    let ids: Vec<String> = v
        .get("transcriptIds")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        ids.iter().any(|id| id == "m_newlive"),
        "a live arrival for the NEW session during the transcript fetch must \
         survive the session-switch reload in coordinatorTranscriptMessages; \
         got ids={ids:?}: {v}"
    );
    assert_true(
        &v,
        "livePresentFinal",
        "the new-session live message must still be visible after the reload: {v}",
    );
    assert_eq!(
        bool_field(&v, "oldSessionTextFinal"),
        Some(false),
        "the old session's text must not leak into the new session: {v}"
    );
}

#[test]
fn finalizing_chat_message_keeps_pending_provisional_until_reload_renders() {
    let Some(v) = harness_json("PENDING_FINALIZE_NO_FLASH") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "pendingUserPresentMid",
        "the pending turn's user bubble must stay visible while the \
         finalizing reload is in flight: {v}",
    );
    assert_true(
        &v,
        "pendingLivePresentMid",
        "the pending turn's live-transcript messages must stay visible \
         while the finalizing reload is in flight: {v}",
    );
    assert_eq!(
        v.get("pendingUserCountFinal").and_then(|x| x.as_i64()),
        Some(1),
        "persisted pending user message must render exactly once: {v}"
    );
    assert_eq!(
        v.get("finalReplyCountFinal").and_then(|x| x.as_i64()),
        Some(1),
        "final reply must render exactly once: {v}"
    );
    assert_eq!(
        bool_field(&v, "optimisticPresentFinal"),
        Some(false),
        "the optimistic bubble must be superseded by the persisted echo: {v}"
    );
}

#[test]
fn send_echo_reconciles_without_replaying_enter_animation_or_scrolling() {
    let Some(v) = harness_json("SEND_ECHO_NO_ENTER_REPLAY") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "optimisticPresentMid",
        "the optimistic bubble must be visible while the send is in flight",
    );
    assert_eq!(
        bool_field(&v, "userEchoHasEnter"),
        Some(false),
        "the persisted echo of a sent message must not replay the enter \
         animation: its text was already on screen as the optimistic \
         bubble, so fading it in again makes the message blink",
    );
    assert_true(
        &v,
        "oldNodeSame",
        "messages that did not change must keep their DOM identity across \
         the send reconciliation",
    );
    assert_eq!(
        bool_field(&v, "optimisticPresentFinal"),
        Some(false),
        "the optimistic bubble must be superseded once the echo renders: {v}"
    );
    assert_eq!(
        v.get("userEchoCount").and_then(|x| x.as_i64()),
        Some(1),
        "the sent user message must render exactly once: {v}"
    );
    assert_eq!(
        v.get("scrollTopFinal").and_then(|x| x.as_i64()),
        Some(100),
        "a user reading history must keep their scroll position while the \
         send reconciles (no scroll reset): {v}"
    );
}

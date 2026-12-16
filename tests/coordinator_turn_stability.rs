//! Regression tests (RED first): during a coordinator-chat turn the latest
//! user message must stay visually stable while the assistant is thinking,
//! reasoning, running tools, ticking its activity status or being refreshed by
//! a poll.
//!
//! Symptom (board card 25af9ef2, recurrence/extension of OPENCO-141/146): after
//! sending, while reasoning/tool/live-step updates stream in, the user's latest
//! message flashes/re-renders and the transcript visibly jumps up and down; it
//! can even get stuck at the bottom below the streaming assistant rows.
//!
//! Behaviour under test (all inside the real `static/app.js`):
//!
//! 1. The optimistic user bubble keeps its DOM identity (same node object, no
//!    remove/reinsert, exactly one copy of its text) across every live frame:
//!    thinking/typing, streamed reasoning partials, tool partials, per-part
//!    `session_event` deltas, the activity ticker and a mid-turn poll reload.
//! 2. It stays in transcript order: above the streamed assistant message, the
//!    live-transcript holder, the typing row and the coordinator turn status
//!    row (never pinned at the bottom while the model reasons).
//! 3. Neither the user bubble nor existing transcript messages replay
//!    `.chat-enter` / `.msg-enter`, and existing message nodes keep identity.
//! 4. Scroll only follows new content while the user is already near the
//!    bottom; a user reading history keeps their scrollTop untouched.
//! 5. When the durable echo finally renders, the optimistic bubble is replaced
//!    exactly once by the echo (no duplicate, correct order) and the
//!    transcript settles without the user message moving below the reply.
//!
//! Harness: `Config::for_test` + `build_app` driven with
//! `tower::ServiceExt::oneshot` for the served `/app.js`, plus a node/gjs
//! DOM-stub harness (the rich `FakeEl` + manual timer registry pattern from
//! `tests/coordinator_chat_live_flash.rs`) that executes the real
//! `appendOptimisticChatMessage`, `handleCoordinatorChatPartial`,
//! `handleSessionStreamEvent`, `loadCoordinatorChat`, `tickChatActivityIndicators`,
//! `renderSessionTranscript` and `patchChatMessageList`. No timers/network.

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
        "opencode-board-coordinator-turn-stability-{}.sqlite",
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

/// The served assets carry the live-turn stability entry points this file
/// exercises behaviourally below.
#[tokio::test]
async fn served_app_js_contains_live_turn_entry_points() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    for needle in [
        "function handleCoordinatorChatPartial(data)",
        "function handleSessionStreamEvent(data)",
        "function appendOptimisticChatMessage(messageText, key)",
        "function renderSessionTranscript(messages, container, card)",
        "function patchChatMessageList(container, desiredNodes, options)",
        "function tickChatActivityIndicators()",
    ] {
        assert!(
            js.contains(needle),
            "served /app.js should contain {needle:?} (live coordinator-chat turn entry point)"
        );
    }
}

/// The ticking activity/typing rows stay single-line so their per-second
/// elapsed text can never reflow the transcript above them.
#[tokio::test]
async fn css_keeps_ticking_activity_rows_single_line() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;
    let rule = css
        .split(".coordinator-chat-typing,")
        .nth(1)
        .unwrap_or_else(|| panic!("style.css should style .coordinator-chat-typing"));
    let rule = &rule[..rule.find('}').unwrap_or(rule.len())];
    for needle in [
        "white-space: nowrap",
        "overflow: hidden",
        "text-overflow: ellipsis",
    ] {
        assert!(
            rule.contains(needle),
            "the ticking typing/activity rows must be single-line ({needle:?}); rule:\n{rule}"
        );
    }
}

// ---------------------------------------------------------------------------
// JS harness: rich-enough FakeEl for the real renderers + manual timers.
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
async function __flushMicro(n) { for (let i = 0; i < (n || 10); i++) await Promise.resolve(); }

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
function __msg(id, kind, created, text, partId) {
  return { id, type: kind, role: kind, time: { created }, content: [{ id: partId || ("p_" + id), type: "text", text }] };
}
function __assistantMsg(id, created, parts) {
  return { id, role: "assistant", time: { created }, content: parts };
}
function __hasEnter(el) {
  if (!el) return null;
  const walk = (e, out) => { out.push(e); (e.children || []).forEach((c) => walk(c, out)); return out; };
  return walk(el, []).some((e) => /(^|\s)(msg-enter|chat-enter)(\s|$)/.test(String(e.className || "")));
}
function __resetCoordinator() {
  __byId.delete("coordinator-chat-messages");
  const el = __list();
  el.scrollTop = 900; el.scrollHeight = 1000; el.clientHeight = 100;
  document.getElementById("session-viewer").hidden = true;
  currentProjectId = "p1";
  isAllProjectsView = false;
  coordinatorChatGeneration = 0;
  coordinatorTranscriptMessages = [__msg("m_old", "assistant", 1000, "OLD TEXT", "p_old")];
  coordinatorUpstreamSessionId = "ses1";
  coordinatorStreamState = chatStreamStateInit("e1", "ses1");
  coordinatorStreamState = chatStreamStateResync(coordinatorStreamState, 4);
  coordinatorChatReloadTimer = null;
  coordinatorChatSendInFlight = false;
  coordinatorChatPendingTurn = false;
  coordinatorChatPendingTurnId = null;
  coordinatorChatQueue = [];
  coordinatorChatSessions = [];
  activeCoordinatorSessionId = "c1";
  coordinatorChatInboxItems = [];
  currentCard = null;
  viewedSessionId = null;
  viewedSessionCardId = null;
  seenMsgIds.clear();
  __timers.length = 0;
  fetchJson = async () => { throw new Error("fetchJson not stubbed in this scenario"); };
  globalThis.fetchJson = fetchJson;
}

let __userNode = null;
const __liveKeys = new Set();
function __noteLive(id) { if (id) __liveKeys.add("s:" + id); }
function __snap(label) {
  const list = __list();
  const kids = list.children;
  const user = kids.find((c) => String(c.textContent || "").includes("HELLO USER TEXT")) || null;
  const progress = [];
  kids.forEach((c, i) => {
    if (!c || !c.classList) return;
    if (c.classList.contains("coordinator-chat-live-transcript") ||
        c.classList.contains("coordinator-chat-typing") ||
        c.classList.contains("coordinator-chat-turn")) { progress.push(i); return; }
    const key = c.dataset ? String(c.dataset.chatKey || "") : "";
    if (key && __liveKeys.has(key)) progress.push(i);
  });
  return {
    label,
    userSame: user !== null && user === __userNode,
    userCount: kids.filter((c) => String(c.textContent || "").includes("HELLO USER TEXT")).length,
    userIndex: user ? kids.indexOf(user) : -1,
    firstProgressIndex: progress.length ? Math.min(...progress) : -1,
    orderOk: !user || !progress.length || kids.indexOf(user) < Math.min(...progress),
    userEnter: __hasEnter(user),
    scrollTop: list.scrollTop,
    pinned: list.scrollTop === list.scrollHeight,
    optimisticPresent: !!list.querySelector(":scope > .coordinator-chat-optimistic"),
    turnPresent: !!list.querySelector(":scope > .coordinator-chat-turn"),
    reasoningBlocks: __count(__text(list), "Reasoning"),
    text: __text(list).replace(/\s+/g, " ").slice(0, 240),
  };
}

function __stubPoll(transcriptValue, messagesValue, turnsValue) {
  fetchJson = async (url) => {
    const u = String(url);
    if (u.includes("/coordinator-chat/messages")) {
      return {
        session_id: "ses1",
        messages: messagesValue || [],
        sessions: [],
        active_coordinator_session_id: "c1",
        coordinator_session_id: "c1",
        turns: turnsValue || [],
      };
    }
    if (u.includes("/coordinator-chat/transcript")) return transcriptValue || [];
    if (u.includes("/coordinator-chat/settings")) return {};
    throw new Error("unexpected fetchJson url: " + u);
  };
  globalThis.fetchJson = fetchJson;
}

async function __driveTurn(frames) {
  const list = __list();
  renderSessionTranscript(coordinatorTranscriptMessages, list, { session_id: "ses1" });
  coordinatorChatPendingTurn = true;
  coordinatorChatSendInFlight = true;
  coordinatorChatPendingTurnId = "turn:t1";
  appendOptimisticChatMessage("HELLO USER TEXT", "turn:t1");
  __userNode = list.children.find((c) => String(c.textContent || "").includes("HELLO USER TEXT")) || null;
  frames.push(__snap("after-send"));

  // Typical sequence: a live reasoning block, a running tool, the matching
  // per-part session events, then the activity ticker and a mid-turn poll.
  handleCoordinatorChatPartial({
    project_id: "p1", coordinator_session_id: "c1",
    messages: [__assistantMsg("m_live", 1500, [{ id: "r1", type: "reasoning", text: "THINK ONE" }])],
  });
  __noteLive("m_live");
  frames.push(__snap("reasoning-partial"));

  handleCoordinatorChatPartial({
    project_id: "p1", coordinator_session_id: "c1",
    messages: [__assistantMsg("m_live", 1500, [
      { id: "r1", type: "reasoning", text: "THINK ONE" },
      { id: "t1", type: "tool", tool: "bash", state: { status: "running", input: "ls" } },
    ])],
  });
  frames.push(__snap("tool-partial"));

  handleSessionStreamEvent({
    type: "session_event", epoch: "e1", seq: 5, session_id: "ses1",
    message_id: "m_live", part_id: "r1", part_type: "reasoning",
    part: { id: "r1", type: "reasoning", text: "THINK ONE MORE", messageID: "m_live" },
    delta: null, status: "responding",
  });
  frames.push(__snap("reasoning-event"));

  handleSessionStreamEvent({
    type: "session_event", epoch: "e1", seq: 6, session_id: "ses1",
    message_id: "m_live", part_id: "t1", part_type: "tool",
    part: { id: "t1", type: "tool", tool: "bash", state: { status: "completed", input: "ls", output: "a b" }, messageID: "m_live" },
    delta: null, status: "tool-completed",
  });
  frames.push(__snap("tool-event"));

  tickChatActivityIndicators();
  frames.push(__snap("ticker"));

  __stubPoll(
    [__msg("m_old", "assistant", 1000, "OLD TEXT", "p_old"),
     __assistantMsg("m_live", 1500, [{ id: "r1", type: "reasoning", text: "THINK ONE MORE" }, { id: "t1", type: "tool", tool: "bash", state: { status: "completed", input: "ls", output: "a b" } }])],
    [],
    [{ id: "t1", status: "partial", user_message_body: "HELLO USER TEXT" }]
  );
  await loadCoordinatorChat("p1");
  await __flushMicro(5);
  frames.push(__snap("poll-no-echo"));

  // Another reasoning delta after the poll must not push the user bubble below.
  handleSessionStreamEvent({
    type: "session_event", epoch: "e1", seq: 7, session_id: "ses1",
    message_id: "m_live", part_id: "r1", part_type: "reasoning",
    part: { id: "r1", type: "reasoning", text: "THINK ONE MORE AGAIN", messageID: "m_live" },
    delta: null, status: "responding",
  });
  frames.push(__snap("reasoning-event-2"));

  // A live partial carrying exactly what the transcript already shows must not
  // be rendered a second time in the holder (duplicate assistant rows that
  // flash away on the next event).
  handleCoordinatorChatPartial({
    project_id: "p1", coordinator_session_id: "c1",
    messages: [__assistantMsg("m_live", 1500, [
      { id: "r1", type: "reasoning", text: "THINK ONE MORE AGAIN" },
      { id: "t1", type: "tool", tool: "bash", state: { status: "completed", input: "ls", output: "a b" } },
    ])],
  });
  frames.push(__snap("reasoning-partial-represented"));

  // The durable echo + final reply render: the optimistic bubble reconciles
  // into the persisted user message exactly once.
  __stubPoll(
    [__msg("m_old", "assistant", 1000, "OLD TEXT", "p_old"),
     __msg("m_user1", "user", 1400, "HELLO USER TEXT", "pu1"),
     __assistantMsg("m_live", 1500, [{ id: "r1", type: "reasoning", text: "THINK ONE MORE AGAIN" }, { id: "t1", type: "tool", tool: "bash", state: { status: "completed", input: "ls", output: "a b" } }, { id: "x1", type: "text", text: "FINAL REPLY" }])],
    [{ id: "st-u", role: "user", body: "HELLO USER TEXT", created_at: "t1" },
     { id: "st-a", role: "coordinator", body: "FINAL REPLY", created_at: "t2" }],
    []
  );
  await loadCoordinatorChat("p1");
  await __flushMicro(5);
  frames.push(__snap("final-echo"));
}

async function scenarioTurnStability() {
  __resetCoordinator();
  const frames = [];
  await __driveTurn(frames);
  return frames;
}

async function scenarioHistoryScroll() {
  __resetCoordinator();
  const list = __list();
  renderSessionTranscript(coordinatorTranscriptMessages, list, { session_id: "ses1" });
  // The user is reading history, far from the bottom: nothing may yank them.
  list.scrollTop = 100; list.scrollHeight = 1000; list.clientHeight = 100;
  const frames = [];
  coordinatorChatPendingTurn = true;
  coordinatorChatSendInFlight = true;
  coordinatorChatPendingTurnId = "turn:t1";
  appendOptimisticChatMessage("HELLO USER TEXT", "turn:t1");
  __userNode = list.children.find((c) => String(c.textContent || "").includes("HELLO USER TEXT")) || null;
  frames.push(__snap("history-after-send"));
  handleCoordinatorChatPartial({
    project_id: "p1", coordinator_session_id: "c1",
    messages: [__assistantMsg("m_live2", 1500, [{ id: "r2", type: "reasoning", text: "THINK TWO" }])],
  });
  __noteLive("m_live2");
  frames.push(__snap("history-partial"));
  handleSessionStreamEvent({
    type: "session_event", epoch: "e1", seq: 5, session_id: "ses1",
    message_id: "m_live2", part_id: "r2", part_type: "reasoning",
    part: { id: "r2", type: "reasoning", text: "THINK TWO MORE", messageID: "m_live2" },
    delta: null, status: "responding",
  });
  frames.push(__snap("history-event"));
  tickChatActivityIndicators();
  frames.push(__snap("history-ticker"));
  return frames;
}

(async () => {
  await __try("TURN_STABILITY", scenarioTurnStability);
  await __try("HISTORY_SCROLL", scenarioHistoryScroll);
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
        "opencode-board-turn-stability-{}.js",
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
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match run("gjs") {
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
                    eprintln!("skipping JS turn-stability harness: neither `node` nor `gjs` found in PATH");
                    None
                }
                Err(e) => panic!("failed to spawn `gjs` for the turn-stability harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the turn-stability harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

static HARNESS_OUTPUT: OnceLock<Option<String>> = OnceLock::new();

fn harness_frames(label: &str) -> Option<Vec<serde_json::Value>> {
    let output = HARNESS_OUTPUT.get_or_init(run_harness_once).as_deref()?;
    let start_marker = format!("===SECTION:{label}===");
    let start = output
        .find(&start_marker)
        .unwrap_or_else(|| panic!("harness output should contain section {label}, got:\n{output}"));
    let rest = &output[start + start_marker.len()..];
    let end = rest.find("===END:").unwrap_or(rest.len());
    let section = rest[..end].trim();
    assert!(
        !section.contains("__ERROR__"),
        "turn-stability harness scenario {label} reported an error:\n{section}\nfull output:\n{output}"
    );
    let parsed: Vec<serde_json::Value> = serde_json::from_str(section).unwrap_or_else(|e| {
        panic!("harness section {label} should emit a JSON array ({e}):\n{section}")
    });
    assert!(
        !parsed.is_empty(),
        "harness section {label} should emit frames"
    );
    Some(parsed)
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
fn optimistic_user_message_stays_stable_and_above_progress_during_live_turn() {
    let Some(frames) = harness_frames("TURN_STABILITY") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    for frame in &frames {
        let label = frame.get("label").and_then(|v| v.as_str()).unwrap_or("?");
        if label == "final-echo" {
            assert_eq!(
                bool_field(frame, "optimisticPresent"),
                Some(false),
                "final echo frame: the optimistic bubble must be superseded once: {frame}"
            );
            assert_eq!(
                frame.get("userCount").and_then(|v| v.as_i64()),
                Some(1),
                "final echo frame: the user message must render exactly once: {frame}"
            );
            assert_true(
                frame,
                "orderOk",
                "final echo frame: user echo must stay above the reply",
            );
            continue;
        }
        assert_true(
            frame,
            "userSame",
            "the optimistic user bubble must keep its DOM identity across every live frame \
             (no remove/reinsert/flash) [live frame]",
        );
        assert_eq!(
            frame.get("userCount").and_then(|v| v.as_i64()),
            Some(1),
            "the user's latest message must appear exactly once in every live frame [{label}]: {frame}"
        );
        assert_true(
            frame,
            "orderOk",
            "the user's latest message must stay above the streamed assistant/progress rows \
             (typing, live holder, coordinator turn) instead of being pinned at the bottom \
             while the model reasons [{label}]",
        );
        assert_eq!(
            bool_field(frame, "userEnter"),
            Some(false),
            "the user bubble must not replay .chat-enter/.msg-enter during the turn [{label}]: {frame}"
        );
        assert!(
            frame
                .get("reasoningBlocks")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                <= 1,
            "the streamed assistant rows must never be rendered twice in one frame (live holder \
             duplicating the main transcript) [{label}]: {frame}"
        );
    }
}

#[test]
fn live_turn_does_not_jitter_scroll_when_near_bottom() {
    let Some(frames) = harness_frames("TURN_STABILITY") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    for frame in &frames {
        assert_true(
            frame,
            "pinned",
            "while the user is at the bottom of the transcript, live updates must keep it \
             pinned to the newest content instead of bouncing the scroll position",
        );
    }
}

#[test]
fn live_turn_never_yanks_a_user_reading_history() {
    let Some(frames) = harness_frames("HISTORY_SCROLL") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    for frame in &frames {
        let label = frame.get("label").and_then(|v| v.as_str()).unwrap_or("?");
        assert_eq!(
            frame.get("scrollTop").and_then(|v| v.as_i64()),
            Some(100),
            "a user reading history must keep their scroll position across live updates [{label}]: {frame}"
        );
        assert_true(
            frame,
            "userSame",
            "the optimistic user bubble must keep its DOM identity while reading history",
        );
        assert_true(
            frame,
            "orderOk",
            "the user's latest message must stay above the progress rows while reading history",
        );
    }
}

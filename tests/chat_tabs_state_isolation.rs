//! OPENCO-177 follow-up review changes: cross-tab state isolation in the
//! single-page tabbed chat frame (`static/app.js`).
//!
//! The AI reviewer found four gaps in the committed tabbed-chat frame:
//!
//! 1. Inline gates (`permissions` / `questions`) were written onto active tabs
//!    by `loadSessionMessages` but never saved/synced by
//!    `saveActiveSessionTabState` / `syncActiveChatTabState`, and
//!    `restoreActiveChatTab` only re-rendered the shared
//!    `#session-permissions` / `#session-inline-questions` containers when one
//!    of those arrays existed. Switching to a tab without gates (or closing a
//!    tab with a pending permission) left the previous tab's Allow/Reject boxes
//!    in the DOM; replying then targeted the wrong card's session.
//! 2. `activateChatTab` did not clear `[data-chat-optimistic]` nodes, which
//!    `patchChatMessageList` keeps via `data-chat-preserve`, so switching tabs
//!    mid-send showed another tab's optimistic user bubble.
//! 3. Tab switches did not invalidate `sessionLoadGeneration`, so an in-flight
//!    `loadSessionMessages` / `openSessionById` could render into the shared
//!    session body after a different tab became active; the outgoing tab was
//!    also not marked `needsRefresh`.
//! 4. `openSessionById` stopped the auto-refresh timer but tab activation
//!    never restarted it; `openChatTab`'s existing-tab branch skipped
//!    `refreshChatTabIfStale`; `renderCard` appended `.card-agent-tree` even
//!    for cards outside In Progress.
//!
//! Coverage: the repo's in-process Axum `Config::for_test` + `build_app` +
//! `oneshot` static-asset harness fetches the served `/app.js`, and a
//! `node`/`gjs` DOM-stub harness executes the real functions from that served
//! script (same pattern as `tests/chat_parity_card_session_optimistic.rs`),
//! alongside function-scoped static contracts on the served JS.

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

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-tabs-state-isolation-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn served_app_js() -> String {
    let app = test_app().await;
    let request = Request::builder()
        .method("GET")
        .uri("/app.js")
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET /app.js should be 200 unauthenticated"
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

/// Extract the body of the `click` listener registered on `$(button_id)` inside
/// `wireEvents()`. The returned string is the balanced `{ ... }` block, so a
/// scenario can execute the real click handler (including any helper it calls)
/// against the DOM stub.
fn js_wire_click_handler_body(js: &str, button_id: &str) -> String {
    let wire = js_function_body(js, "wireEvents");
    let anchor = format!("$({button_id:?})");
    let anchor_pos = wire
        .find(&anchor)
        .unwrap_or_else(|| panic!("expected {anchor} in wireEvents()"));
    let tail = &wire[anchor_pos..];
    let listener_pos = tail
        .find(".addEventListener(\"click\"")
        .unwrap_or_else(|| panic!("expected a click listener near {anchor} in wireEvents()"));
    let after = &tail[listener_pos..];
    let open = after
        .find('{')
        .unwrap_or_else(|| panic!("expected a click handler body near {anchor}"));
    let synthetic = format!("function __drawerClickHandler(){}", &after[open..]);
    js_function_body(&synthetic, "__drawerClickHandler").to_owned()
}

fn snippet(region: &str) -> String {
    let trimmed = region.trim();
    if trimmed.chars().count() > 1200 {
        format!("{}…", trimmed.chars().take(1200).collect::<String>())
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

// ---------------------------------------------------------------------------
// DOM-stub harness executing the real served app.js under node / gjs.
// Adapted from tests/chat_parity_card_session_optimistic.rs.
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
globalThis.fetch = async () => { throw new Error("no fetch configured in harness"); };
globalThis.WebSocket = function () {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.requestAnimationFrame = (fn) => { try { fn(); } catch (e) {} return 1; };
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.NodeFilter = { SHOW_TEXT: 4, FILTER_ACCEPT: 1, FILTER_REJECT: 3 };
globalThis.__intervalIds = 0;
globalThis.__intervals = {};
globalThis.setInterval = () => { globalThis.__intervalIds += 1; return globalThis.__intervalIds; };
globalThis.clearInterval = (id) => { globalThis.__intervals[id] = false; };
// Controllable timer capture so scenarios can assert that a pending reload
// timer is cancelled on tab switch and can fire a captured callback after a
// switch to prove the generation guard prevents cross-tab painting.
globalThis.__timers = {};
globalThis.__timerSeq = 0;
globalThis.setTimeout = (fn, delay) => {
  globalThis.__timerSeq += 1;
  const id = globalThis.__timerSeq;
  globalThis.__timers[id] = { id, fn, delay, cleared: false };
  return id;
};
globalThis.clearTimeout = (id) => {
  if (globalThis.__timers[id]) globalThis.__timers[id].cleared = true;
};
"###;

/// Shared driver utilities prepended to every scenario.
const HARNESS_HELPERS: &str = r###"
function __line(label, value) { console.log(label + "=" + value); }
function __walk(el, out) { (el.children || []).forEach((c) => { out.push(c); __walk(c, out); }); return out; }
function __all(root) { return __walk(root, []); }
function __text(id) { return String(document.getElementById(id).textContent || ""); }
function __gateMarkers() {
  return {
    perm: __text("session-permissions"),
    questions: __text("session-inline-questions")
  };
}
function __jsonResponse(data) {
  return { ok: true, status: 200, statusText: "OK", text: async () => JSON.stringify(data) };
}
function __initTabs() {
  chatTabsState = chatTabsStateInit();
  sessionLoadGeneration = 0;
  stopSessionViewerAutoRefresh();
  document.getElementById("session-viewer").hidden = false;
}
"###;

fn run_harness(js: &str, driver: &str) -> String {
    let stripped = js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nsetupOpenInOpenCodeMenus();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_HELPERS}\n{driver}\n");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode_board_chat_tabs_state_isolation_{}_{}.js",
        std::process::id(),
        nanos
    ));
    std::fs::write(&path, &script)
        .unwrap_or_else(|e| panic!("failed to write harness {}: {e}", path.display()));

    let run = |program: &str| -> Result<std::process::Output, std::io::Error> {
        Command::new(program).arg(&path).output()
    };
    let result = match run("node") {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => match run("gjs") {
            Ok(output) => output,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!("skipping DOM harness: neither `node` nor `gjs` found in PATH");
                let _ = std::fs::remove_file(&path);
                return String::new();
            }
            Err(e) => panic!("failed to spawn `gjs` for the harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the harness: {e}"),
    };
    let stdout = String::from_utf8_lossy(&result.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    let _ = std::fs::remove_file(&path);
    assert!(
        result.status.success(),
        "DOM harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        result.status
    );
    format!("{stdout}\n{stderr}")
}

fn harness_line<'a>(output: &'a str, key: &str) -> &'a str {
    let needle = format!("{key}=");
    output
        .lines()
        .find_map(|line| line.find(&needle).map(|idx| &line[idx + needle.len()..]))
        .unwrap_or_else(|| panic!("DOM harness did not emit `{key}`; output:\n{output}"))
        .trim()
}

// ---------------------------------------------------------------------------
// 1. Inline permission/question gates must be per-tab and cleared on switch,
//    restore and close (executable DOM harness).
// ---------------------------------------------------------------------------

const GATES_DRIVER: &str = r###"
(async function () {
  __initTabs();
  const permA = { id: "perm-card-a", sessionID: "sess-a", action: "bash", message: "ALLOW_A_ONLY" };
  const questionA = {
    id: "quest-card-a", sessionID: "sess-a", title: "QUESTION_A_ONLY",
    questions: [{ header: "Proceed?", question: "Confirm A", options: ["yes", "no"] }]
  };
  globalThis.fetch = async (url) => {
    const u = String(url);
    if (u.indexOf("/api/cards/card-a/messages") === 0) {
      return __jsonResponse([
        { id: "msg-a", type: "user", text: "A transcript", time: { created: 1 } }
      ]);
    }
    if (u.indexOf("/api/cards/card-a/session-permissions") === 0) return __jsonResponse([permA]);
    if (u.indexOf("/api/opencode/questions") === 0) return __jsonResponse([questionA]);
    return __jsonResponse([]);
  };
  const tabA = openChatTab({
    id: "tab-a", kind: "session", cardId: "card-a", sessionId: "sess-a",
    title: "A", card: { id: "card-a", session_id: "sess-a", title: "A" }
  });
  await loadSessionMessages("card-a");
  __line("A_PERM_LOADED", __text("session-permissions").indexOf("ALLOW_A_ONLY") >= 0 ? "1" : "0");
  __line("A_QUEST_LOADED", __text("session-inline-questions").indexOf("QUESTION_A_ONLY") >= 0 ? "1" : "0");

  // Switching to a standalone tab without stored gates must clear inherited
  // DOM gates instead of leaving A's Allow/Reject boxes on screen.
  const tabB = openChatTab({
    id: "tab-b", kind: "session", cardId: "card-b", sessionId: "sess-b",
    title: "B"
  });
  __line("B_PERM_LEAK", __text("session-permissions").indexOf("ALLOW_A_ONLY") >= 0 ? "1" : "0");
  __line("B_QUEST_LEAK", __text("session-inline-questions").indexOf("QUESTION_A_ONLY") >= 0 ? "1" : "0");

  // Simulate B's gate fetch returning empty lists, then switch back to A:
  // A's pending gates must be restored from its own saved tab state.
  document.getElementById("session-permissions").innerHTML = "";
  document.getElementById("session-inline-questions").innerHTML = "";
  activateChatTab("tab-a");
  __line("A_PERM_RESTORED", __text("session-permissions").indexOf("ALLOW_A_ONLY") >= 0 ? "1" : "0");
  __line("A_QUEST_RESTORED", __text("session-inline-questions").indexOf("QUESTION_A_ONLY") >= 0 ? "1" : "0");

  // Closing a tab with pending gates must clear both shared gate containers.
  closeChatTab("tab-a");
  __line("CLOSE_PERM_LEAK", __text("session-permissions").indexOf("ALLOW_A_ONLY") >= 0 ? "1" : "0");
  __line("CLOSE_QUEST_LEAK", __text("session-inline-questions").indexOf("QUESTION_A_ONLY") >= 0 ? "1" : "0");
})();
"###;

#[tokio::test]
async fn inline_gates_are_per_tab_and_clear_on_switch_restore_and_close() {
    let output = run_harness(&served_app_js().await, GATES_DRIVER);
    if output.is_empty() {
        return;
    }
    for (key, expected) in [
        ("A_PERM_LOADED", "1"),
        ("A_QUEST_LOADED", "1"),
        ("A_PERM_RESTORED", "1"),
        ("A_QUEST_RESTORED", "1"),
        ("B_PERM_LEAK", "0"),
        ("B_QUEST_LEAK", "0"),
        ("CLOSE_PERM_LEAK", "0"),
        ("CLOSE_QUEST_LEAK", "0"),
    ] {
        assert_eq!(
            harness_line(&output, key),
            expected,
            "{key} should be {expected}; harness output:\n{output}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Static contracts on the tab state save/sync/restore/close helpers.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tab_state_helpers_persist_and_unconditionally_restore_inline_gates() {
    let js = served_app_js().await;

    for name in ["saveActiveSessionTabState", "syncActiveChatTabState"] {
        let body = js_function_body(&js, name);
        assert!(
            body.contains("permissions") && body.contains("questions"),
            "{name} must persist the active tab's inline permissions/questions; body was:\n{}",
            snippet(body)
        );
    }

    let restore = js_function_body(&js, "restoreActiveChatTab");
    assert!(
        !restore
            .contains("if (Array.isArray(active.permissions) || Array.isArray(active.questions))"),
        "restoreActiveChatTab must not guard gate re-rendering behind stored gate arrays \
         (an empty/absent array must clear the shared containers); body was:\n{}",
        snippet(restore)
    );
    assert!(
        restore.contains("renderSessionPermissions(")
            && restore.contains("renderSessionQuestions("),
        "restoreActiveChatTab must always re-render both inline permission and question \
         containers for the active session tab; body was:\n{}",
        snippet(restore)
    );
    assert!(
        restore.contains("active.permissions") && restore.contains("active.questions"),
        "restoreActiveChatTab should restore the active tab's permissions/questions \
         (with an empty fallback when absent) so a tab with no gates clears \
         inherited DOM gates; body was:\n{}",
        snippet(restore)
    );

    let close = js_function_body(&js, "closeChatTab");
    assert_contains_all(
        close,
        "closeChatTab()",
        &["session-permissions", "session-inline-questions"],
    );
}

// ---------------------------------------------------------------------------
// 3. Tab activation clears optimistic bubbles, invalidates in-flight loads,
//    marks the outgoing tab stale and manages auto-refresh (executable).
// ---------------------------------------------------------------------------

const ACTIVATION_DRIVER: &str = r###"
(async function () {
  __initTabs();
  let resolveDeferred = null;
  const deferred = new Promise((resolve) => { resolveDeferred = resolve; });
  globalThis.fetch = async (url) => {
    const u = String(url);
    if (u.indexOf("/api/cards/card-a/messages") === 0) return deferred;
    if (u.indexOf("/api/cards/card-a/session-permissions") === 0) return __jsonResponse([]);
    if (u.indexOf("/api/opencode/questions") === 0) return __jsonResponse([]);
    return __jsonResponse([]);
  };
  const tabA = openChatTab({
    id: "tab-a", kind: "session", cardId: "card-a", sessionId: "sess-a",
    title: "A", card: { id: "card-a", session_id: "sess-a", title: "A" }
  });
  const tabB = openChatTab({
    id: "tab-b", kind: "session", cardId: "card-b", sessionId: "sess-b",
    title: "B", card: { id: "card-b", session_id: "sess-b", title: "B" }
  });
  tabA.messages = [{ id: "m-a", type: "user", text: "A_TRANSCRIPT", time: { created: 1 } }];
  tabB.messages = [{ id: "m-b", type: "user", text: "B_TRANSCRIPT", time: { created: 2 } }];
  activateChatTab("tab-a");
  appendOptimisticSessionMessage("UNSENT_BUBBLE_A", []);
  const bodyEl = document.getElementById("session-viewer-body");
  __line("OPT_BEFORE", __all(bodyEl).filter((n) => n.hasAttribute("data-chat-optimistic")).length);

  // Start an in-flight load for A, then switch to B mid-load.
  const inflight = loadSessionMessages("card-a");
  const genBefore = sessionLoadGeneration;
  activateChatTab("tab-b");
  __line("GEN_INVALIDATED", sessionLoadGeneration > genBefore ? "1" : "0");
  __line("A_MARKED_STALE", tabA.needsRefresh === true ? "1" : "0");
  __line("OPT_LEAK", __all(bodyEl).filter((n) => n.hasAttribute("data-chat-optimistic")).length);
  __line("AUTO_REFRESH_SESSION", sessionViewerTimer ? "1" : "0");

  resolveDeferred(__jsonResponse([
    { id: "msg-stale-a", type: "user", text: "STALE_A_MESSAGE", time: { created: 3 } }
  ]));
  await inflight;
  const bodyText = String(bodyEl.textContent || "");
  __line("STALE_RENDER_LEAK", bodyText.indexOf("STALE_A_MESSAGE") >= 0 ? "1" : "0");
  __line("B_TRANSCRIPT_VISIBLE", bodyText.indexOf("B_TRANSCRIPT") >= 0 ? "1" : "0");

  activateChatTab("coordinator");
  __line("AUTO_REFRESH_COORDINATOR", sessionViewerTimer ? "1" : "0");
})();
"###;

#[tokio::test]
async fn activating_tab_clears_optimistic_bubbles_and_invalidates_stale_loads() {
    let output = run_harness(&served_app_js().await, ACTIVATION_DRIVER);
    if output.is_empty() {
        return;
    }
    for (key, expected) in [
        ("OPT_BEFORE", "1"),
        ("GEN_INVALIDATED", "1"),
        ("A_MARKED_STALE", "1"),
        ("OPT_LEAK", "0"),
        ("AUTO_REFRESH_SESSION", "1"),
        ("STALE_RENDER_LEAK", "0"),
        ("B_TRANSCRIPT_VISIBLE", "1"),
        ("AUTO_REFRESH_COORDINATOR", "0"),
    ] {
        assert_eq!(
            harness_line(&output, key),
            expected,
            "{key} should be {expected}; harness output:\n{output}"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Static contracts on activation/open/close race and refresh wiring.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn activation_and_open_close_invalidate_loads_and_manage_refresh() {
    let js = served_app_js().await;
    // The tab-switch flow (activateChatTab plus any helper it calls) must
    // clear optimistic nodes, invalidate in-flight loads, mark the outgoing
    // session tab stale and manage the auto-refresh timer.
    let switch_flow = [
        "activateChatTab",
        "cycleChatTab",
        "openChatTab",
        "closeChatTab",
        "refreshChatTabIfStale",
    ]
    .iter()
    .map(|name| js_function_body(&js, name))
    .collect::<Vec<_>>()
    .join("\n");
    assert_contains_all(
        &switch_flow,
        "chat tab switch flow",
        &[
            "clearSessionChatOptimistic",
            "sessionLoadGeneration",
            "needsRefresh",
            "startSessionViewerAutoRefresh",
            "stopSessionViewerAutoRefresh",
        ],
    );

    let open = js_function_body(&js, "openChatTab");
    assert!(
        open.contains("refreshChatTabIfStale"),
        "openChatTab must call refreshChatTabIfStale when focusing an existing stale tab; \
         body was:\n{}",
        snippet(open)
    );

    let close = js_function_body(&js, "closeChatTab");
    assert!(
        close.contains("sessionLoadGeneration"),
        "closeChatTab should invalidate in-flight loads when closing a tab; body was:\n{}",
        snippet(close)
    );
}

// ---------------------------------------------------------------------------
// 5. openChatTab refreshes an existing stale tab (executable).
// ---------------------------------------------------------------------------

const STALE_TAB_DRIVER: &str = r###"
(async function () {
  __initTabs();
  let messageFetches = 0;
  globalThis.fetch = async (url) => {
    const u = String(url);
    if (u.indexOf("/api/cards/card-a/messages") === 0) {
      messageFetches += 1;
      return __jsonResponse([
        { id: "fresh-a", type: "user", text: "FRESH_A", time: { created: 9 } }
      ]);
    }
    if (u.indexOf("/api/cards/card-a/session-permissions") === 0) return __jsonResponse([]);
    if (u.indexOf("/api/opencode/questions") === 0) return __jsonResponse([]);
    return __jsonResponse([]);
  };
  const tabA = openChatTab({
    id: "tab-a", kind: "session", cardId: "card-a", sessionId: "sess-a",
    title: "A", card: { id: "card-a", session_id: "sess-a", title: "A" }
  });
  activateChatTab("coordinator");
  tabA.needsRefresh = true;
  const before = messageFetches;
  openChatTab({ id: "tab-a" });
  await Promise.resolve();
  await Promise.resolve();
  __line("STALE_CLEARED", tabA.needsRefresh === true ? "0" : "1");
  __line("STALE_RELOAD", messageFetches > before ? "1" : "0");
})();
"###;

#[tokio::test]
async fn open_chat_tab_refreshes_existing_stale_tab() {
    let output = run_harness(&served_app_js().await, STALE_TAB_DRIVER);
    if output.is_empty() {
        return;
    }
    for (key, expected) in [("STALE_CLEARED", "1"), ("STALE_RELOAD", "1")] {
        assert_eq!(
            harness_line(&output, key),
            expected,
            "{key} should be {expected}; harness output:\n{output}"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. renderCard only shows .card-agent-tree for In Progress cards.
// ---------------------------------------------------------------------------

const AGENT_TREE_DRIVER: &str = r###"
(function () {
  function cardWith(listKind) {
    return {
      id: "card-177", title: "Tabbed chat", ticket_key: "OPENCO-177",
      list_kind: listKind, session_id: "sess-177", session_running: listKind === "in_progress",
      agent_slug: "build", model_id: "claude",
      live_session_tree: [{
        id: "sess-177", role: "implementer", agent: "build",
        model_id: "claude", running: true,
        children: [{ id: "child-1", role: "subagent", agent: "review", running: true }]
      }]
    };
  }
  const reviewEl = renderCard(cardWith("review"), {});
  __line("REVIEW_TREE", __all(reviewEl).filter((n) => n.classList && n.classList.contains("card-agent-tree")).length);
  const ipEl = renderCard(cardWith("in_progress"), {});
  const ipTrees = __all(ipEl).filter((n) => n.classList && n.classList.contains("card-agent-tree"));
  __line("IP_TREE", ipTrees.length);
  __line("IP_RUNNING_DOT", ipTrees.length && ipTrees[0].innerHTML.indexOf("card-agent-running-dot") >= 0 ? "1" : "0");
  const readyEl = renderCard(cardWith("ready"), {});
  __line("READY_TREE", __all(readyEl).filter((n) => n.classList && n.classList.contains("card-agent-tree")).length);
})();
"###;

#[tokio::test]
async fn render_card_gates_agent_tree_behind_in_progress() {
    let output = run_harness(&served_app_js().await, AGENT_TREE_DRIVER);
    if output.is_empty() {
        return;
    }
    for (key, expected) in [
        ("REVIEW_TREE", "0"),
        ("READY_TREE", "0"),
        ("IP_TREE", "1"),
        ("IP_RUNNING_DOT", "1"),
    ] {
        assert_eq!(
            harness_line(&output, key),
            expected,
            "{key} should be {expected}; harness output:\n{output}"
        );
    }

    let js = served_app_js().await;
    let render_card = js_function_body(&js, "renderCard");
    assert!(
        render_card.contains("quickInProgress && hasAgentTreeData")
            || render_card.contains("hasAgentTreeData && quickInProgress"),
        "renderCard must gate `.card-agent-tree` rendering behind quickInProgress \
         (cardIsInProgress) so non-In-Progress cards never get a stale tree; \
         body was:\n{}",
        snippet(render_card)
    );
}

// ---------------------------------------------------------------------------
// 7. Review round 2 (1): drawer "Jump into session" buttons must close the
//    drawer so the inert `#main-layout` / `#chat-frame` becomes visible and
//    focusable while opening the correct chat tab (executable click handlers).
// ---------------------------------------------------------------------------

const DRAWER_CHAT_FRAME_DRIVER: &str = r###"
(async function () {
  __VIEW_HANDLER_BODY__
  __REVIEW_HANDLER_BODY__
  __initTabs();
  document.contains = () => true;
  const app = document.getElementById("app");
  const main = document.getElementById("main-layout");
  const drawer = document.getElementById("card-drawer");
  const backdrop = document.getElementById("card-drawer-backdrop");
  for (const child of [main, drawer, backdrop]) {
    child.parentNode = app;
    child.parentElement = app;
  }
  app.children = [main, drawer, backdrop];

  const card = {
    id: "card-177", title: "Review round 2", ticket_key: "OPENCO-177",
    session_id: "sess-177", list_kind: "review",
    review_session: { session_id: "rev-177", agent: "review" }
  };
  globalThis.fetch = async (url) => {
    const u = String(url);
    if (u.indexOf("/api/cards/card-177") === 0) return __jsonResponse(card);
    return __jsonResponse([]);
  };
  function openDrawerState() {
    currentCard = card;
    drawer.hidden = false;
    backdrop.hidden = false;
    document.body.classList.add("drawer-modal-open");
    setCardDrawerBackgroundInert(true);
  }
  function observableState() {
    const tab = chatTabsActive(chatTabsState);
    return {
      drawerHidden: drawer.hidden === true,
      backdropHidden: backdrop.hidden === true,
      mainInert: !!main.inert,
      mainAria: main.getAttribute("aria-hidden"),
      bodyModal: document.body.classList.contains("drawer-modal-open"),
      tabId: tab ? String(tab.id || "") : "",
      tabCardId: tab ? String(tab.cardId || (tab.card && tab.card.id) || "") : "",
      tabSessionId: tab ? String(tab.sessionId || tab.viewedSessionId || "") : "",
    };
  }

  // Reproduce the drawer-open state: setCardDrawerBackgroundInert(true)
  // inerts #main-layout (which contains #chat-frame).
  openDrawerState();
  const before = observableState();
  __line("SETUP_MAIN_INERT", before.mainInert && before.mainAria === "true" ? "1" : "0");
  __line("SETUP_DRAWER_OPEN", !before.drawerHidden && !before.backdropHidden ? "1" : "0");

  // (a) "Jump into session" (drawer-view-session-btn)
  await __drawerViewSessionClick();
  for (let i = 0; i < 12; i += 1) await Promise.resolve();
  const jump = observableState();
  __line("JUMP_DRAWER_CLOSED", jump.drawerHidden ? "1" : "0");
  __line("JUMP_BACKDROP_CLOSED", jump.backdropHidden ? "1" : "0");
  __line("JUMP_MAIN_NOT_INERT", !jump.mainInert && jump.mainAria !== "true" ? "1" : "0");
  __line("JUMP_BODY_MODAL_CLEARED", !jump.bodyModal ? "1" : "0");
  __line("JUMP_TAB_OPEN", jump.tabId ? "1" : "0");
  __line("JUMP_TAB_CARD", jump.tabCardId === "card-177" ? "1" : "0");

  // (b) "Jump into reviewer session" (drawer-review-session-btn)
  openDrawerState();
  const beforeReview = observableState();
  __line("REVIEW_SETUP_MAIN_INERT", beforeReview.mainInert ? "1" : "0");
  await __drawerReviewSessionClick();
  for (let i = 0; i < 12; i += 1) await Promise.resolve();
  const rev = observableState();
  __line("REVIEW_DRAWER_CLOSED", rev.drawerHidden ? "1" : "0");
  __line("REVIEW_BACKDROP_CLOSED", rev.backdropHidden ? "1" : "0");
  __line("REVIEW_MAIN_NOT_INERT", !rev.mainInert && rev.mainAria !== "true" ? "1" : "0");
  __line("REVIEW_BODY_MODAL_CLEARED", !rev.bodyModal ? "1" : "0");
  __line("REVIEW_TAB_OPEN", rev.tabId ? "1" : "0");
  __line("REVIEW_TAB_CARD", rev.tabCardId === "card-177" ? "1" : "0");
  __line("REVIEW_TAB_SESSION", rev.tabSessionId === "rev-177" ? "1" : "0");
})();
"###;

#[tokio::test]
async fn drawer_jump_into_session_buttons_close_drawer_and_reveal_chat_frame() {
    let js = served_app_js().await;
    let view_handler = js_wire_click_handler_body(&js, "drawer-view-session-btn");
    let review_handler = js_wire_click_handler_body(&js, "drawer-review-session-btn");
    let driver = DRAWER_CHAT_FRAME_DRIVER
        .replace(
            "__VIEW_HANDLER_BODY__",
            &format!("async function __drawerViewSessionClick() {view_handler}"),
        )
        .replace(
            "__REVIEW_HANDLER_BODY__",
            &format!("async function __drawerReviewSessionClick() {review_handler}"),
        );
    let output = run_harness(&js, &driver);
    if output.is_empty() {
        return;
    }
    for (key, expected) in [
        ("SETUP_MAIN_INERT", "1"),
        ("SETUP_DRAWER_OPEN", "1"),
        ("JUMP_DRAWER_CLOSED", "1"),
        ("JUMP_BACKDROP_CLOSED", "1"),
        ("JUMP_MAIN_NOT_INERT", "1"),
        ("JUMP_BODY_MODAL_CLEARED", "1"),
        ("JUMP_TAB_OPEN", "1"),
        ("JUMP_TAB_CARD", "1"),
        ("REVIEW_SETUP_MAIN_INERT", "1"),
        ("REVIEW_DRAWER_CLOSED", "1"),
        ("REVIEW_BACKDROP_CLOSED", "1"),
        ("REVIEW_MAIN_NOT_INERT", "1"),
        ("REVIEW_BODY_MODAL_CLEARED", "1"),
        ("REVIEW_TAB_OPEN", "1"),
        ("REVIEW_TAB_CARD", "1"),
        ("REVIEW_TAB_SESSION", "1"),
    ] {
        assert_eq!(
            harness_line(&output, key),
            expected,
            "{key} should be {expected}; harness output:\n{output}"
        );
    }
}

// ---------------------------------------------------------------------------
// 8. Review round 2 (2): a gates fetch from a background tab must not paint
//    stale Allow/Reject boxes or inline questions into the newly active tab.
// ---------------------------------------------------------------------------

const DEFERRED_GATES_DRIVER: &str = r###"
(async function () {
  __initTabs();
  let permissionFetches = 0;
  let questionFetches = 0;
  let deferQuestions = false;
  let resolvePermissions = null;
  let resolveQuestions = null;
  const permissionsPending = new Promise((resolve) => { resolvePermissions = resolve; });
  const permA = {
    id: "perm-card-a", sessionID: "sess-a", action: "ALLOW_A_ONLY"
  };
  const questionA = {
    id: "quest-card-a", sessionID: "sess-a", title: "QUESTION_A_ONLY",
    questions: [{ header: "Proceed?", question: "Confirm A", options: ["yes", "no"] }]
  };
  globalThis.fetch = async (url) => {
    const u = String(url);
    if (u.indexOf("/api/cards/card-a/messages") === 0) {
      return __jsonResponse([
        { id: "msg-a", type: "user", text: "A_TRANSCRIPT", time: { created: 1 } }
      ]);
    }
    if (u.indexOf("/api/cards/card-b/messages") === 0) {
      return __jsonResponse([
        { id: "msg-b", type: "user", text: "B_TRANSCRIPT", time: { created: 2 } }
      ]);
    }
    if (u.indexOf("/api/cards/card-a/session-permissions") === 0) {
      permissionFetches += 1;
      return permissionsPending;
    }
    if (u.indexOf("/api/opencode/questions") === 0) {
      questionFetches += 1;
      if (deferQuestions && questionFetches > 1) {
        return new Promise((resolve) => { resolveQuestions = resolve; });
      }
      return __jsonResponse([]);
    }
    return __jsonResponse([]);
  };

  openChatTab({
    id: "tab-a", kind: "session", cardId: "card-a", sessionId: "sess-a",
    title: "A", card: { id: "card-a", session_id: "sess-a", title: "A" }
  });
  openChatTab({
    id: "tab-b", kind: "session", cardId: "card-b", sessionId: "sess-b",
    title: "B", card: { id: "card-b", session_id: "sess-b", title: "B" }
  });
  await loadSessionMessages("card-b");
  activateChatTab("tab-a");
  deferQuestions = true;
  const inflight = loadSessionMessages("card-a");
  for (let i = 0; i < 12; i += 1) await Promise.resolve();
  __line("GATES_IN_FLIGHT", permissionFetches === 1 ? "1" : "0");

  // Switch to B while A's permissions/questions fetches are still pending.
  activateChatTab("tab-b");
  const generationAtSwitch = sessionLoadGeneration;
  let permissionRendersAfterSwitch = 0;
  let questionRendersAfterSwitch = 0;
  const origRenderPermissions = renderSessionPermissions;
  const origRenderQuestions = renderSessionQuestions;
  renderSessionPermissions = function (...args) {
    permissionRendersAfterSwitch += 1;
    return origRenderPermissions.apply(this, args);
  };
  renderSessionQuestions = function (...args) {
    questionRendersAfterSwitch += 1;
    return origRenderQuestions.apply(this, args);
  };

  // Resolve A's gates now that B is active. (A generation guard may bail
  // before the second questions fetch starts, so resolve only if pending.)
  resolvePermissions(__jsonResponse([permA]));
  for (let i = 0; i < 8; i += 1) await Promise.resolve();
  if (typeof resolveQuestions === "function") {
    resolveQuestions(__jsonResponse([questionA]));
  }
  await inflight;
  for (let i = 0; i < 6; i += 1) await Promise.resolve();

  __line("PERM_LEAK", __text("session-permissions").indexOf("ALLOW_A_ONLY") >= 0 ? "1" : "0");
  __line("QUEST_LEAK", __text("session-inline-questions").indexOf("QUESTION_A_ONLY") >= 0 ? "1" : "0");
  __line("PERM_RENDERS_AFTER_SWITCH", permissionRendersAfterSwitch);
  __line("QUEST_RENDERS_AFTER_SWITCH", questionRendersAfterSwitch);
  __line("GENERATION_UNCHANGED", sessionLoadGeneration === generationAtSwitch ? "1" : "0");
  const active = chatTabsActive(chatTabsState);
  __line("ACTIVE_TAB", active ? String(active.id) : "");
  __line("B_TRANSCRIPT_VISIBLE", __text("session-viewer-body").indexOf("B_TRANSCRIPT") >= 0 ? "1" : "0");
})();
"###;

#[tokio::test]
async fn inflight_gates_fetch_does_not_leak_into_active_tab() {
    let output = run_harness(&served_app_js().await, DEFERRED_GATES_DRIVER);
    if output.is_empty() {
        return;
    }
    for (key, expected) in [
        ("GATES_IN_FLIGHT", "1"),
        ("PERM_LEAK", "0"),
        ("QUEST_LEAK", "0"),
        ("PERM_RENDERS_AFTER_SWITCH", "0"),
        ("QUEST_RENDERS_AFTER_SWITCH", "0"),
        ("GENERATION_UNCHANGED", "1"),
        ("ACTIVE_TAB", "tab-b"),
        ("B_TRANSCRIPT_VISIBLE", "1"),
    ] {
        assert_eq!(
            harness_line(&output, key),
            expected,
            "{key} should be {expected}; harness output:\n{output}"
        );
    }
}

#[tokio::test]
async fn load_session_gates_guards_rendering_with_expected_generation() {
    let js = served_app_js().await;
    let gates = js_function_body(&js, "loadSessionGates");
    let guard_pos = gates
        .find("sessionLoadGeneration")
        .or_else(|| gates.find("activeSessionChatCard"))
        .or_else(|| gates.find("activeSessionChatTab"))
        .unwrap_or_else(|| {
            panic!(
                "loadSessionGates must bail before rendering when the expected \
                 load generation no longer matches sessionLoadGeneration (or check \
                 that the gate's card/tab is still active); body was:\n{}",
                snippet(gates)
            )
        });
    let has_generation_check = gates.contains("!== sessionLoadGeneration")
        || gates.contains("!= sessionLoadGeneration")
        || gates.contains("sessionLoadGeneration !==")
        || gates.contains("sessionLoadGeneration !=");
    let has_active_card_check = gates.contains("activeSessionChatCard")
        || gates.contains("activeSessionChatTab")
        || gates.contains("activeSessionChatCardId");
    assert!(
        gates[guard_pos..].contains("return") && (has_generation_check || has_active_card_check),
        "loadSessionGates must compare the expected generation against \
         sessionLoadGeneration (or verify the card/tab is still active) and \
         return before painting stale gates; body was:\n{}",
        snippet(gates)
    );
    let first_render = gates
        .find("renderSessionPermissions(")
        .or_else(|| gates.find("renderSessionQuestions("))
        .expect("loadSessionGates should still render permissions/questions for the active tab");
    assert!(
        guard_pos < first_render,
        "the generation guard in loadSessionGates must precede gate rendering; body was:\n{}",
        snippet(gates)
    );

    // The other gate refresh path must go through the guarded loader rather
    // than painting shared gate containers itself.
    let refresh = js_function_body(&js, "scheduleSessionGatesRefresh");
    assert_contains_all(
        refresh,
        "scheduleSessionGatesRefresh()",
        &["loadSessionGates("],
    );
    assert!(
        !refresh.contains("renderSessionPermissions(")
            && !refresh.contains("renderSessionQuestions("),
        "scheduleSessionGatesRefresh must delegate rendering to the guarded \
         loadSessionGates; body was:\n{}",
        snippet(refresh)
    );
}

// ---------------------------------------------------------------------------
// 9. Review round 3 follow-ups: cross-tab isolation of pending reload timers,
//    global session activity state, and card vs reviewer/standalone tabs.
// ---------------------------------------------------------------------------

/// (1) Pending `session_update` and stream-resync reload timers must be
/// cancelled on tab activation/open/close, and a captured callback must never
/// paint the outgoing tab's transcript/header/gates over the active tab.
const STALE_RELOAD_TIMER_DRIVER: &str = r###"
(async function () {
  __initTabs();
  globalThis.fetch = async (url) => {
    const u = String(url);
    if (u.indexOf("/api/cards/card-a/messages") === 0) {
      return __jsonResponse([
        { id: "m-a", type: "user", text: "A_TRANSCRIPT", time: { created: 1 } }
      ]);
    }
    if (u.indexOf("/api/cards/card-b/messages") === 0) {
      return __jsonResponse([
        { id: "m-b", type: "user", text: "B_TRANSCRIPT", time: { created: 2 } }
      ]);
    }
    return __jsonResponse([]);
  };
  openChatTab({
    id: "tab-a", kind: "session", cardId: "card-a", sessionId: "sess-a",
    title: "A", ticket_key: "A-1",
    card: { id: "card-a", session_id: "sess-a", title: "A", ticket_key: "A-1" }
  });
  openChatTab({
    id: "tab-b", kind: "session", cardId: "card-b", sessionId: "sess-b",
    title: "B", ticket_key: "B-1",
    card: { id: "card-b", session_id: "sess-b", title: "B", ticket_key: "B-1" }
  });
  activateChatTab("tab-b");
  await loadSessionMessages("card-b");
  activateChatTab("tab-a");
  await loadSessionMessages("card-a");
  __line("SETUP_A_TRANSCRIPT", __text("session-viewer-body").indexOf("A_TRANSCRIPT") >= 0 ? "1" : "0");
  __line("SETUP_A_TITLE", __text("session-viewer-title").indexOf("A-1") >= 0 ? "1" : "0");

  handleSessionUpdate({ type: "session_update", session_id: "sess-a" });
  const timerEntry = globalThis.__timers[sessionUpdateReloadTimer];
  __line("SETUP_UPDATE_TIMER", timerEntry && !timerEntry.cleared ? "1" : "0");
  activateChatTab("tab-b");
  __line("UPDATE_TIMER_CLEARED_ON_ACTIVATE", timerEntry && timerEntry.cleared ? "1" : "0");
  const genAtSwitch = sessionLoadGeneration;
  if (timerEntry && typeof timerEntry.fn === "function") {
    await timerEntry.fn();
    for (let i = 0; i < 12; i += 1) await Promise.resolve();
  }
  const bodyText = __text("session-viewer-body");
  __line("UPDATE_A_LEAK_IN_B_BODY", bodyText.indexOf("A_TRANSCRIPT") >= 0 ? "1" : "0");
  __line("UPDATE_B_TRANSCRIPT_VISIBLE", bodyText.indexOf("B_TRANSCRIPT") >= 0 ? "1" : "0");
  __line("UPDATE_B_TITLE_INTACT", __text("session-viewer-title").indexOf("B-1") >= 0 ? "1" : "0");
  __line("UPDATE_GENERATION_UNCHANGED", sessionLoadGeneration === genAtSwitch ? "1" : "0");

  // Stream resync branch has the same stale-timer hazard via sessionCardId.
  activateChatTab("tab-a");
  await loadSessionMessages("card-a");
  viewedSessionId = "sess-a";
  viewedSessionCardId = "card-a";
  document.getElementById("session-viewer-session-id").textContent = "sess-a";
  sessionStreamState = Object.assign(
    chatStreamStateForSession(sessionStreamState, "sess-a"),
    { epoch: "e1", lastSeq: 0, maxSeq: 0 }
  );
  handleSessionStreamEvent({
    type: "session_event", session_id: "sess-a", epoch: "e1", seq: 7,
    part_type: "text", status: "running"
  });
  const resyncEntry = globalThis.__timers[sessionUpdateReloadTimer];
  __line("SETUP_RESYNC_TIMER", resyncEntry && !resyncEntry.cleared ? "1" : "0");
  activateChatTab("tab-b");
  __line("RESYNC_TIMER_CLEARED_ON_ACTIVATE", resyncEntry && resyncEntry.cleared ? "1" : "0");
  const genAtResyncSwitch = sessionLoadGeneration;
  if (resyncEntry && typeof resyncEntry.fn === "function") {
    await resyncEntry.fn();
    for (let i = 0; i < 12; i += 1) await Promise.resolve();
  }
  __line("RESYNC_A_LEAK_IN_B", __text("session-viewer-body").indexOf("A_TRANSCRIPT") >= 0 ? "1" : "0");
  __line("RESYNC_B_TRANSCRIPT_VISIBLE", __text("session-viewer-body").indexOf("B_TRANSCRIPT") >= 0 ? "1" : "0");
  __line("RESYNC_GENERATION_UNCHANGED", sessionLoadGeneration === genAtResyncSwitch ? "1" : "0");

  // openChatTab and closeChatTab must clear pending reload timers too.
  activateChatTab("tab-a");
  await loadSessionMessages("card-a");
  handleSessionUpdate({ type: "session_update", session_id: "sess-a" });
  const openEntry = globalThis.__timers[sessionUpdateReloadTimer];
  openChatTab({ id: "tab-b" });
  __line("UPDATE_TIMER_CLEARED_ON_OPEN", openEntry && openEntry.cleared ? "1" : "0");

  activateChatTab("tab-a");
  await loadSessionMessages("card-a");
  handleSessionUpdate({ type: "session_update", session_id: "sess-a" });
  const closeEntry = globalThis.__timers[sessionUpdateReloadTimer];
  closeChatTab("tab-a");
  __line("UPDATE_TIMER_CLEARED_ON_CLOSE", closeEntry && closeEntry.cleared ? "1" : "0");
})();
"###;

/// (2) `sessionChatActivityState` must not leak a running tab's activity row
/// or ticker into an idle tab after a switch.
const SESSION_ACTIVITY_ISOLATION_DRIVER: &str = r###"
(function () {
  __initTabs();
  openChatTab({
    id: "tab-a", kind: "session", cardId: "card-a", sessionId: "sess-a",
    title: "A", card: { id: "card-a", session_id: "sess-a", title: "A" }
  });
  openChatTab({
    id: "tab-b", kind: "session", cardId: "card-b", sessionId: "sess-b",
    title: "B", card: { id: "card-b", session_id: "sess-b", title: "B" }
  });
  activateChatTab("tab-a");
  updateSessionChatStatus({ running: true, step: "Working…" });
  const activityEl = document.getElementById("session-chat-activity");
  __line("SETUP_A_ACTIVITY", !activityEl.hidden && __text("session-chat-activity").indexOf("Working") >= 0 ? "1" : "0");
  __line("SETUP_A_TICKER", chatActivityTicker ? "1" : "0");

  activateChatTab("tab-b");
  const bActivityCleared = activityEl.hidden || __text("session-chat-activity").indexOf("Working") < 0;
  __line("B_ACTIVITY_CLEARED", bActivityCleared ? "1" : "0");
  __line("B_TICKER_STOPPED", !chatActivityTicker ? "1" : "0");
  __line("B_RUNNING_CLEARED", !sessionChatRunning ? "1" : "0");
  tickChatActivityIndicators();
  __line("B_ACTIVITY_AFTER_TICK", (activityEl.hidden || __text("session-chat-activity").indexOf("Working") < 0) ? "1" : "0");
  __line("B_TICKER_AFTER_TICK", !chatActivityTicker ? "1" : "0");

  // Switching back to the running tab must restore its running state (or
  // re-render it from the tab's saved sessionRunning/statusText).
  activateChatTab("tab-a");
  const activityRestored = !activityEl.hidden && __text("session-chat-activity").indexOf("Working") >= 0;
  const statusReRendered = __text("session-viewer-status").indexOf("Working") >= 0;
  __line("A_BACK_SANE", (sessionChatRunning && (activityRestored || statusReRendered)) ? "1" : "0");
})();
"###;

/// (3) A card's session tab and its reviewer/standalone tab must be distinct
/// tabs, in either opening order, while the reviewer tab keeps card context.
const CARD_VS_REVIEWER_TAB_DRIVER: &str = r###"
(async function () {
  __initTabs();
  const card = {
    id: "card-177", title: "Card A", ticket_key: "OPENCO-177",
    session_id: "sess-177", list_kind: "review",
    review_session: { session_id: "rev-177", agent: "review" }
  };
  globalThis.fetch = async (url) => {
    const u = String(url);
    if (u === "/api/cards/card-177") return __jsonResponse(card);
    if (u.indexOf("/api/cards/card-177/messages") === 0) {
      return __jsonResponse([
        { id: "m-card", type: "user", text: "CARD_TRANSCRIPT", time: { created: 1 } }
      ]);
    }
    if (u.indexOf("/api/session/rev-177/messages") === 0) {
      return __jsonResponse([
        { id: "m-rev", type: "user", text: "REVIEWER_TRANSCRIPT", time: { created: 2 } }
      ]);
    }
    return __jsonResponse([]);
  };
  currentCard = card;

  // Order 1: card session first, then reviewer session, then card again.
  await openCardSessionChat(card);
  __line("ORDER1_CARD_TRANSCRIPT", __text("session-viewer-body").indexOf("CARD_TRANSCRIPT") >= 0 ? "1" : "0");
  await openReviewerSessionChat(card);
  const tabs1 = chatTabsState.tabs || [];
  const cardTab1 = tabs1.find((t) => t && t.id === "card:card-177");
  const revTab1 = tabs1.find((t) => t && String(t.viewedSessionId || "") === "rev-177");
  __line("ORDER1_TWO_TABS", tabs1.length >= 2 ? "1" : "0");
  __line("ORDER1_REVIEWER_VIEWED", viewedSessionId === "rev-177" ? "1" : "0");
  __line("ORDER1_REVIEWER_TRANSCRIPT", __text("session-viewer-body").indexOf("REVIEWER_TRANSCRIPT") >= 0 ? "1" : "0");
  __line("ORDER1_CARD_TAB_DISTINCT", !!cardTab1 && !!revTab1 && cardTab1 !== revTab1 ? "1" : "0");
  __line("ORDER1_CARD_TAB_NOT_REVIEWER", !!cardTab1 && String(cardTab1.viewedSessionId || "") !== "rev-177" ? "1" : "0");

  await openCardSessionChat(card);
  const active1 = chatTabsActive(chatTabsState);
  __line("ORDER1_ACTIVE_IS_CARD_TAB", !!active1 && active1.id === "card:card-177" ? "1" : "0");
  __line("ORDER1_ACTIVE_VIEWED_NOT_REVIEWER", viewedSessionId !== "rev-177" ? "1" : "0");
  __line("ORDER1_CARD_TRANSCRIPT_RESTORED", __text("session-viewer-body").indexOf("CARD_TRANSCRIPT") >= 0 ? "1" : "0");
  __line("ORDER1_CARD_HEADER", __text("session-viewer-title").indexOf("Card A") >= 0 && __text("session-viewer-title").indexOf("Reviewer") < 0 ? "1" : "0");

  // Order 2: reviewer session first, then card session, then close the card tab.
  __initTabs();
  await openReviewerSessionChat(card);
  __line("ORDER2_REVIEWER_VIEWED", viewedSessionId === "rev-177" ? "1" : "0");
  __line("ORDER2_REVIEWER_TRANSCRIPT", __text("session-viewer-body").indexOf("REVIEWER_TRANSCRIPT") >= 0 ? "1" : "0");
  await openCardSessionChat(card);
  const tabs2 = chatTabsState.tabs || [];
  const cardTab2 = tabs2.find((t) => t && t.id === "card:card-177");
  const revTab2 = tabs2.find((t) => t && String(t.viewedSessionId || "") === "rev-177");
  const active2 = chatTabsActive(chatTabsState);
  __line("ORDER2_TWO_TABS", tabs2.length >= 2 ? "1" : "0");
  __line("ORDER2_CARD_TAB_SEPARATE", !!cardTab2 && !!revTab2 && cardTab2 !== revTab2 ? "1" : "0");
  __line("ORDER2_ACTIVE_VIEWED_NOT_REVIEWER", viewedSessionId !== "rev-177" ? "1" : "0");
  __line("ORDER2_CARD_TRANSCRIPT", __text("session-viewer-body").indexOf("CARD_TRANSCRIPT") >= 0 ? "1" : "0");
  __line("ORDER2_CARD_HEADER", __text("session-viewer-title").indexOf("Card A") >= 0 && __text("session-viewer-title").indexOf("Reviewer") < 0 ? "1" : "0");
  if (active2 && cardTab2) closeChatTab(active2.id);
  __line("ORDER2_BACK_TO_REVIEWER", viewedSessionId === "rev-177" && __text("session-viewer-body").indexOf("REVIEWER_TRANSCRIPT") >= 0 ? "1" : "0");
})();
"###;

#[tokio::test]
async fn review_round_three_cross_tab_isolation_regressions() {
    let js = served_app_js().await;
    let mut failures: Vec<String> = Vec::new();

    // (1) Executable stale reload timer scenario (session_update + stream
    // resync, activate/open/close cancellation + generation guard).
    let out = run_harness(&js, STALE_RELOAD_TIMER_DRIVER);
    if !out.is_empty() {
        for (key, expected) in [
            ("SETUP_A_TRANSCRIPT", "1"),
            ("SETUP_A_TITLE", "1"),
            ("SETUP_UPDATE_TIMER", "1"),
            ("UPDATE_TIMER_CLEARED_ON_ACTIVATE", "1"),
            ("UPDATE_A_LEAK_IN_B_BODY", "0"),
            ("UPDATE_B_TRANSCRIPT_VISIBLE", "1"),
            ("UPDATE_B_TITLE_INTACT", "1"),
            ("UPDATE_GENERATION_UNCHANGED", "1"),
            ("SETUP_RESYNC_TIMER", "1"),
            ("RESYNC_TIMER_CLEARED_ON_ACTIVATE", "1"),
            ("RESYNC_A_LEAK_IN_B", "0"),
            ("RESYNC_B_TRANSCRIPT_VISIBLE", "1"),
            ("RESYNC_GENERATION_UNCHANGED", "1"),
            ("UPDATE_TIMER_CLEARED_ON_OPEN", "1"),
            ("UPDATE_TIMER_CLEARED_ON_CLOSE", "1"),
        ] {
            let actual = harness_line(&out, key);
            if actual != expected {
                failures.push(format!("(1) {key} was `{actual}`, expected `{expected}`"));
            }
        }
    }
    // Narrow static contract: tab activation/open/close cancel pending
    // `sessionUpdateReloadTimer` rather than leaving a cross-tab reload armed.
    for name in ["activateChatTab", "openChatTab", "closeChatTab"] {
        let body = js_function_body(&js, name);
        if !(body.contains("sessionUpdateReloadTimer") && body.contains("clearTimeout")) {
            failures.push(format!(
                "(1) {name} must clear sessionUpdateReloadTimer (via clearTimeout); body was:\n{}",
                snippet(body)
            ));
        }
    }

    // (2) Executable session activity isolation scenario.
    let out = run_harness(&js, SESSION_ACTIVITY_ISOLATION_DRIVER);
    if !out.is_empty() {
        for (key, expected) in [
            ("SETUP_A_ACTIVITY", "1"),
            ("SETUP_A_TICKER", "1"),
            ("B_ACTIVITY_CLEARED", "1"),
            ("B_TICKER_STOPPED", "1"),
            ("B_RUNNING_CLEARED", "1"),
            ("B_ACTIVITY_AFTER_TICK", "1"),
            ("B_TICKER_AFTER_TICK", "1"),
            ("A_BACK_SANE", "1"),
        ] {
            let actual = harness_line(&out, key);
            if actual != expected {
                failures.push(format!("(2) {key} was `{actual}`, expected `{expected}`"));
            }
        }
    }

    // (3) Executable card vs reviewer/standalone tab separation scenario.
    let out = run_harness(&js, CARD_VS_REVIEWER_TAB_DRIVER);
    if !out.is_empty() {
        for (key, expected) in [
            ("ORDER1_CARD_TRANSCRIPT", "1"),
            ("ORDER1_TWO_TABS", "1"),
            ("ORDER1_REVIEWER_VIEWED", "1"),
            ("ORDER1_REVIEWER_TRANSCRIPT", "1"),
            ("ORDER1_CARD_TAB_DISTINCT", "1"),
            ("ORDER1_CARD_TAB_NOT_REVIEWER", "1"),
            ("ORDER1_ACTIVE_IS_CARD_TAB", "1"),
            ("ORDER1_ACTIVE_VIEWED_NOT_REVIEWER", "1"),
            ("ORDER1_CARD_TRANSCRIPT_RESTORED", "1"),
            ("ORDER1_CARD_HEADER", "1"),
            ("ORDER2_REVIEWER_VIEWED", "1"),
            ("ORDER2_REVIEWER_TRANSCRIPT", "1"),
            ("ORDER2_TWO_TABS", "1"),
            ("ORDER2_CARD_TAB_SEPARATE", "1"),
            ("ORDER2_ACTIVE_VIEWED_NOT_REVIEWER", "1"),
            ("ORDER2_CARD_TRANSCRIPT", "1"),
            ("ORDER2_CARD_HEADER", "1"),
            ("ORDER2_BACK_TO_REVIEWER", "1"),
        ] {
            let actual = harness_line(&out, key);
            if actual != expected {
                failures.push(format!("(3) {key} was `{actual}`, expected `{expected}`"));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "Review round 3 cross-tab isolation regressions failed:\n{}",
        failures.join("\n")
    );
}

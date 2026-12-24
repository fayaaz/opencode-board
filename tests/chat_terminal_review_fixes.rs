//! RED-phase regression contract for the five chat-terminal review fixes on
//! `board/5619b8ef`:
//! 1. prompt history never hijacks a non-empty composer (and modifier-arrow
//!    variants are ignored); `resetChatPromptHistoryState` does not pre-arm
//!    `activeKey` with the live scope;
//! 2. Shift+Tab cycles only enabled primary agents (mode/enabled metadata
//!    propagated from profiles, builtins and OpenCode agents);
//! 3. palette slash commands (`/compact`, `/undo`, `/redo`, `/help`) preserve
//!    an unrelated composer draft on both success and error paths;
//! 4. palette shortcut hints advertise only genuinely bound keys;
//! 5. opening the palette expands a collapsed chat frame.
//!
//! Follows the repo's AGENTS.md §7 harness: in-process Axum app via
//! `Config::for_test(<temp sqlite>)` + `build_app` + `tower::ServiceExt::oneshot`
//! serving the embedded static assets, plus DOM-free pure-block and DOM-stub
//! behavioural harnesses running the real served `static/app.js` under
//! `node` (fallback `gjs`).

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
const HISTORY_PURE_BEGIN: &str = "// BEGIN chat-prompt-history-pure";
const HISTORY_PURE_END: &str = "// END chat-prompt-history-pure";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-terminal-review-fixes-{}.sqlite",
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

fn extract_marked_block(source: &str, begin: &str, end: &str) -> Option<String> {
    let start = source.find(begin)? + begin.len();
    let rel_end = source[start..].find(end)?;
    Some(source[start..start + rel_end].to_string())
}

/// Extract `function <name>(...) { ... }` ignoring braces in strings/comments.
fn js_function_body_opt<'a>(js: &'a str, name: &str) -> Option<&'a str> {
    let marker = format!("function {name}(");
    let start = js.find(&marker)?;
    let open = start + js[start..].find('{')?;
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
                    return Some(&js[open..i + 1]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unterminated body for {name}");
}

/// Pull the real `bindChatComposerKeys(...)` statement out of `wireEvents()`.
fn js_wire_bind_statement_opt<'a>(js: &'a str, input_var: &str) -> Option<&'a str> {
    let wire = js_function_body_opt(js, "wireEvents")?;
    let anchor = format!("bindChatComposerKeys({input_var}");
    let start = wire.find(&anchor)?;
    let open = start
        + wire[start..]
            .find('(')
            .unwrap_or_else(|| panic!("expected '(' for {anchor}"));
    let bytes = wire.as_bytes();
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
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    let end = i + 1;
                    let semi = wire[end..]
                        .find(';')
                        .map(|rel| end + rel + 1)
                        .unwrap_or(end);
                    return Some(&wire[start..semi]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unterminated bindChatComposerKeys statement for {input_var}");
}

fn unique_harness_path(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_chat_terminal_review_fixes_{tag}_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

fn run_js_harness(script: &str, path: &PathBuf) -> Option<String> {
    std::fs::write(path, script)
        .unwrap_or_else(|e| panic!("failed to write harness {}: {e}", path.display()));
    let run = |program: &str| -> Result<std::process::Output, std::io::Error> {
        Command::new(program).arg(path).output()
    };
    let result = match run("node") {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => match run("gjs") {
            Ok(output) => output,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!("skipping JS harness: neither `node` nor `gjs` found in PATH");
                let _ = std::fs::remove_file(path);
                return None;
            }
            Err(e) => panic!("failed to spawn `gjs` for the harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the harness: {e}"),
    };
    let stdout = String::from_utf8_lossy(&result.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    let _ = std::fs::remove_file(path);
    Some(format!("{stdout}\n{stderr}"))
}

// ---------------------------------------------------------------------------
// 1. DOM-free pure contracts (history hijack, primary-agent cycle, hints)
// ---------------------------------------------------------------------------

const REVIEW_PURE_HARNESS_JS: &str = r#"
(function () {
  var __pureFails = [];
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) __pureFails.push(label + " expected " + e + " got " + a);
  }
  function assertTrue(value, label) {
    if (!value) __pureFails.push(label + " expected truthy got " + JSON.stringify(value));
  }

  // -- 1. Non-empty composer is never hijacked, regardless of activeKey -----
  var entries = ["first", "second", "third"];
  var s0 = { activeKey: "", browsing: false, index: 0, draft: "" };
  var preArmed = { activeKey: "session:card-a", browsing: false, index: 0, draft: "" };
  var kept = chatPromptHistoryStep(preArmed, "session:card-a", entries, "ArrowUp", "my multi-line draft");
  assertEq(kept.handled, false, "pre-armed activeKey never hijacks a non-empty composer");
  assertEq(kept.value, "my multi-line draft", "pre-armed activeKey leaves the draft unchanged");
  assertEq(kept.state.browsing, false, "pre-armed activeKey does not start browsing on non-empty composer");
  var keptBlank = chatPromptHistoryStep(s0, "session:card-a", entries, "ArrowUp", "typing");
  assertEq(keptBlank.handled, false, "blank activeKey never hijacks a non-empty composer");
  assertEq(keptBlank.value, "typing", "blank activeKey leaves the draft unchanged");
  var fromEmpty = chatPromptHistoryStep(s0, "session:card-a", entries, "ArrowUp", "");
  assertEq(fromEmpty.handled, true, "empty composer still navigates history");
  assertEq(fromEmpty.value, "third", "empty composer picks newest-last entry");
  assertEq(fromEmpty.state.browsing, true, "empty composer starts browsing");

  // -- 2. chatAgentCycleOptions skips mode=subagent and enabled=false -------
  var opts = [
    { value: "", disabled: false },
    { value: "build", disabled: false, mode: "primary", enabled: true },
    { value: "general", disabled: false, mode: "subagent", enabled: true },
    { value: "explore", disabled: false, mode: "SUBAGENT" },
    { value: "disabled-agent", disabled: false, mode: "primary", enabled: false },
    { value: "review", disabled: false, enabled: false },
    { value: "plan", disabled: false, mode: "primary" }
  ];
  assertEq(chatAgentCycleOptions(opts, "", 1), "build", "forward from placeholder picks first enabled primary");
  assertEq(chatAgentCycleOptions(opts, "build", 1), "plan", "forward skips subagent and enabled=false");
  assertEq(chatAgentCycleOptions(opts, "plan", 1), "build", "forward wraps among enabled primary agents");
  assertEq(chatAgentCycleOptions(opts, "", -1), "plan", "backward from placeholder wraps to last enabled primary");
  assertEq(chatAgentCycleOptions(opts, "plan", -1), "build", "backward skips subagent and enabled=false");
  assertEq(chatAgentCycleOptions(opts, "build", -1), "plan", "backward wraps to last enabled primary");
  assertEq(chatAgentCycleOptions(opts, "general", 1), "build", "unknown/subagent current value picks first enabled primary");
  assertEq(chatAgentCycleOptions(opts, "explore", -1), "plan", "unknown/subagent current value backward picks last enabled primary");
  assertEq(chatAgentCycleOptions([{ value: "", disabled: false }, { value: "s", mode: "subagent" }], "", 1),
    null, "no enabled primary options");

  // -- 4. Palette advertises only genuinely bound shortcut hints -----------
  var allowed = ["", "End", "/compact", "/undo", "/redo", "/help"];
  var forbidden = ["Ctrl+Tab", "Ctrl+Shift+S", "F5", "Ctrl+Shift+A", "Ctrl+M",
    "Ctrl+,", "Ctrl+Shift+D", "Ctrl+Shift+N", "!"];
  var surfaces = ["coordinator", "session"];
  for (var s = 0; s < surfaces.length; s += 1) {
    var actions = chatPaletteActionsForSurface(surfaces[s]);
    for (var i = 0; i < actions.length; i += 1) {
      var hint = actions[i].shortcut;
      assertTrue(allowed.indexOf(hint) >= 0,
        surfaces[s] + " palette action " + actions[i].id + " advertises only bound shortcut hints (got " + JSON.stringify(hint) + ")");
      assertTrue(forbidden.indexOf(hint) < 0,
        surfaces[s] + " palette action " + actions[i].id + " must not advertise unbound shortcut " + JSON.stringify(hint));
    }
  }

  if (__pureFails.length) {
    for (var f = 0; f < __pureFails.length; f += 1) console.log("PURE_FAIL=" + __pureFails[f]);
  } else {
    console.log("CHAT_TERMINAL_REVIEW_FIXES_PURE_OK");
  }
})();
"#;

// ---------------------------------------------------------------------------
// 2. DOM-stub behavioural harness executing the real served static/app.js
// ---------------------------------------------------------------------------

const DOM_STUB: &str = r###"
const __store = {};
globalThis.__focused = [];
globalThis.localStorage = {
  getItem: (k) => (Object.prototype.hasOwnProperty.call(__store, k) ? __store[k] : null),
  setItem: (k, v) => { __store[k] = String(v); },
  removeItem: (k) => { delete __store[k]; }
};
globalThis.__store = __store;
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
    this._value = "";
    this._first = null;
    this.parentNode = null;
    this.parentElement = null;
    this.id = "";
    this.hidden = false;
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
  get value() { return this._value; }
  set value(v) { this._value = String(v == null ? "" : v); }
  get options() { return this.children.filter((c) => c.tagName === "OPTION"); }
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
      const valM = tagStr.match(/\bvalue="([^"]*)"/);
      if (valM) child.value = valM[1];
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
  focus() { globalThis.__focused.push(this.id || this.tagName); }
  blur() {}
  scrollIntoView() {}
  setSelectionRange() {}
  click() {
    const ev = { preventDefault: () => {}, stopPropagation: () => {}, target: this };
    const hs = (this._listeners.click || []).slice();
    let result;
    for (const h of hs) { result = h(ev); }
    if (typeof this.onclick === "function") result = this.onclick(ev);
    return result;
  }
  fire(type, ev) {
    const hs = (this._listeners[type] || []).slice();
    for (const h of hs) h(ev);
    return ev;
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
try { globalThis.window = globalThis; } catch (e) {}
try { if (!globalThis.navigator) globalThis.navigator = { userAgent: "harness" }; } catch (e) {}
try { globalThis.location = { href: "http://127.0.0.1/", search: "", pathname: "/" }; } catch (e) {}
globalThis.Event = function (type, init) { this.type = type; this.bubbles = !!(init && init.bubbles); };
globalThis.fetch = async () => { throw new Error("no fetch configured in harness"); };
globalThis.WebSocket = function () {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.requestAnimationFrame = (fn) => { try { fn(); } catch (e) {} return 1; };
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.NodeFilter = { SHOW_TEXT: 4, FILTER_ACCEPT: 1, FILTER_REJECT: 3 };
globalThis.__intervalIds = 0;
globalThis.setInterval = () => { globalThis.__intervalIds += 1; return globalThis.__intervalIds; };
globalThis.clearInterval = () => {};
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

const REVIEW_DOM_DRIVER_TEMPLATE: &str = r###"
(async function () {
  const __fails = [];
  function __check(ok, label) { if (!ok) __fails.push(label); }
  function __eq(actual, expected, label) {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
      __fails.push(label + " (expected " + JSON.stringify(expected) + ", got " + JSON.stringify(actual) + ")");
    }
  }
  function __key(el, key, opts) {
    const o = opts || {};
    const ev = {
      key: key, shiftKey: !!o.shiftKey, ctrlKey: !!o.ctrlKey,
      altKey: !!o.altKey, metaKey: !!o.metaKey, isComposing: false,
      defaultPrevented: false,
      preventDefault: function () { this.defaultPrevented = true; },
      stopPropagation: function () {}
    };
    return el.fire("keydown", ev);
  }
  function __browsing(surface) {
    return !!(typeof chatPromptHistoryState !== "undefined" &&
      chatPromptHistoryState && chatPromptHistoryState[surface] &&
      chatPromptHistoryState[surface].browsing);
  }

  const __messages = [];
  setMessage = function (text) { __messages.push(String(text || "")); };
  loadSessionMessages = async function () {};
  loadCoordinatorChat = async function () {};
  loadBoard = async function () {};
  let __saveClicks = 0;
  let __slashPosts = [];
  let __slashFail = false;
  globalThis.fetch = async function (url, init) {
    const u = String(url || "");
    const method = String((init && init.method) || "GET").toUpperCase();
    if (method === "POST" && (u.indexOf("/session-command") >= 0 || u.indexOf("/coordinator-command") >= 0)) {
      __slashPosts.push({ url: u, body: JSON.parse(String((init && init.body) || "{}")) });
      if (__slashFail) {
        return {
          ok: false, status: 500, statusText: "Slash failed",
          text: async () => '{"error":"Slash failed"}'
        };
      }
    }
    return { ok: true, status: 200, text: async () => "{}", json: async () => ({}) };
  };

  currentProjectId = "proj-a";
  isAllProjectsView = false;
  activeCoordinatorSessionId = "coord-sess-a";
  chatCommandPaletteState.open = false;

  const coordInput = document.getElementById("coordinator-chat-input");
  const sessionInput = document.getElementById("session-chat-input");
  const agentSelect = document.getElementById("chat-agent-select");
  const saveBtn = document.getElementById("chat-model-save-btn");
  saveBtn.addEventListener("click", () => { __saveClicks += 1; });

  var coordinatorChatInputEl = coordInput;
  var sessionChatInput = sessionInput;
  __WIRE_BIND_COORD__
  __WIRE_BIND_SESSION__

  chatTabsState = chatTabsStateInit();
  openChatTab({
    id: "tab-card-a", kind: "session", cardId: "card-a",
    title: "Card A", card: { id: "card-a", session_id: "s-a", title: "Card A" }
  });

  // === 1. Prompt history never hijacks a non-empty composer ==============
  const keyCardA = chatPromptHistoryKey({ surface: "session", cardId: "card-a" });
  const keyCoordA = chatPromptHistoryKey({ surface: "coordinator", projectId: "proj-a", coordinatorSessionId: "coord-sess-a" });
  recordChatPromptHistory(keyCardA, "CARD_A_1");
  recordChatPromptHistory(keyCardA, "CARD_A_2");
  recordChatPromptHistory(keyCoordA, "COORD_A_1");

  resetChatPromptHistoryState("session");
  resetChatPromptHistoryState("coordinator");
  __eq(chatPromptHistoryState.session.activeKey, "", "resetChatPromptHistoryState(session) does not pre-arm activeKey with the live scope");
  __eq(chatPromptHistoryState.coordinator.activeKey, "", "resetChatPromptHistoryState(coordinator) does not pre-arm activeKey with the live scope");
  __eq(chatPromptHistoryState.session.browsing, false, "reset clears browsing");
  __eq(chatPromptHistoryState.session.draft, "", "reset clears draft");

  sessionInput.value = "my multi-line\ndraft";
  let ev = __key(sessionInput, "ArrowUp");
  __check(!ev.defaultPrevented, "ArrowUp on non-empty session composer does not preventDefault");
  __eq(sessionInput.value, "my multi-line\ndraft", "ArrowUp preserves a multi-line draft after opening a card session");
  __check(!__browsing("session"), "ArrowUp on non-empty session composer does not start browsing");
  coordInput.value = "coordinator draft";
  ev = __key(coordInput, "ArrowUp");
  __check(!ev.defaultPrevented, "ArrowUp on non-empty coordinator composer does not preventDefault");
  __eq(coordInput.value, "coordinator draft", "ArrowUp preserves a non-empty coordinator draft");
  __check(!__browsing("coordinator"), "ArrowUp on non-empty coordinator composer does not start browsing");

  // Modifier-arrow variants are not history navigation.
  const mods = [
    { shiftKey: true }, { altKey: true }, { ctrlKey: true }, { metaKey: true }
  ];
  for (const mod of mods) {
    for (const key of ["ArrowUp", "ArrowDown"]) {
      coordInput.value = "modifier draft";
      ev = __key(coordInput, key, mod);
      __check(!ev.defaultPrevented, key + " with " + Object.keys(mod)[0] + " does not preventDefault");
      __eq(coordInput.value, "modifier draft", key + " with " + Object.keys(mod)[0] + " leaves composer value");
      __check(!__browsing("coordinator"), key + " with " + Object.keys(mod)[0] + " does not start browsing");
      coordInput.value = "";
      ev = __key(coordInput, key, mod);
      __check(!ev.defaultPrevented, key + " with " + Object.keys(mod)[0] + " on empty composer is ignored");
      __eq(coordInput.value, "", key + " with " + Object.keys(mod)[0] + " on empty composer leaves value empty");
      __check(!__browsing("coordinator"), key + " with " + Object.keys(mod)[0] + " on empty composer does not start browsing");
    }
  }

  // Clear the composer before navigating; draft restoration still works.
  sessionInput.value = "";
  ev = __key(sessionInput, "ArrowUp");
  __check(ev.defaultPrevented, "ArrowUp on empty session composer navigates history");
  __eq(sessionInput.value, "CARD_A_2", "session ArrowUp picks newest-last entry");
  __check(__browsing("session"), "session browsing starts from empty composer");
  __key(sessionInput, "ArrowUp");
  __eq(sessionInput.value, "CARD_A_1", "session ArrowUp continues older");
  __key(sessionInput, "ArrowDown");
  __eq(sessionInput.value, "CARD_A_2", "session ArrowDown goes newer");
  ev = __key(sessionInput, "ArrowDown");
  __check(ev.defaultPrevented, "session ArrowDown past newest preventsDefault");
  __eq(sessionInput.value, "", "session ArrowDown past newest restores the original empty draft");
  __check(!__browsing("session"), "session browsing ends after draft restore");

  // === 2. Shift+Tab cycles only enabled primary agents ====================
  agentsByProjectId = {
    "proj-a": [
      { slug: "custom-primary", name: "Custom primary", mode: "primary", enabled: true },
      { slug: "sub-agent", name: "Sub agent", mode: "subagent", enabled: true },
      { slug: "disabled-agent", name: "Disabled", mode: "primary", enabled: false }
    ]
  };
  coordinatorChatBuiltins = [
    { slug: "build", name: "build", mode: "primary" },
    { slug: "general", name: "general", mode: "subagent" },
    { slug: "explore", name: "explore", mode: "SUBAGENT" }
  ];
  coordinatorChatOpencodeAgents = [
    { slug: "global-primary", name: "Global primary", mode: "primary", enabled: true },
    { slug: "global-sub", name: "Global sub", mode: "subagent" },
    { slug: "global-disabled", name: "Global disabled", enabled: false }
  ];
  populateChatAgentSelect("");
  const optByVal = {};
  for (const opt of agentSelect.options) optByVal[opt.value] = opt;
  __eq(optByVal["sub-agent"] && optByVal["sub-agent"].dataset.mode &&
    String(optByVal["sub-agent"].dataset.mode).toLowerCase(), "subagent",
    "populateChatAgentSelect propagates mode from agentsByProjectId");
  __check(!!optByVal["disabled-agent"] &&
    (optByVal["disabled-agent"].disabled === true || optByVal["disabled-agent"].dataset.enabled === "false"),
    "populateChatAgentSelect propagates enabled=false from agentsByProjectId");
  __eq(optByVal["explore"] && optByVal["explore"].dataset.mode &&
    String(optByVal["explore"].dataset.mode).toLowerCase(), "subagent",
    "populateChatAgentSelect propagates mode from coordinatorChatBuiltins");
  __eq(optByVal["global-sub"] && optByVal["global-sub"].dataset.mode &&
    String(optByVal["global-sub"].dataset.mode).toLowerCase(), "subagent",
    "populateChatAgentSelect propagates mode from coordinatorChatOpencodeAgents");
  __check(!!optByVal["global-disabled"] &&
    (optByVal["global-disabled"].disabled === true || optByVal["global-disabled"].dataset.enabled === "false"),
    "populateChatAgentSelect propagates enabled=false from coordinatorChatOpencodeAgents");

  agentSelect.value = "";
  const savesBefore = __saveClicks;
  const seen = [];
  for (let i = 0; i < 7; i += 1) {
    __key(coordInput, "Tab", { shiftKey: true });
    seen.push(agentSelect.value);
  }
  __eq(seen, ["build", "custom-primary", "global-primary", "build", "custom-primary", "global-primary", "build"],
    "Shift+Tab cycles only enabled primary agents and wraps correctly");
  __check(__saveClicks > savesBefore, "Shift+Tab persists the selected primary agent");

  // === 3. Palette slash commands preserve an unrelated composer draft ====
  sessionInput.value = "draft I must keep";
  __slashPosts = [];
  let ok = await executeChatCommandPaletteAction("compact", "session");
  __eq(ok, true, "palette compact action dispatches the slash command");
  __eq(__slashPosts.length, 1, "palette compact performs one session-command POST");
  __eq(__slashPosts[0] && __slashPosts[0].body, { name: "compact", text: "" },
    "palette compact dispatches /compact");
  __eq(sessionInput.value, "draft I must keep",
    "palette /compact preserves the unrelated session composer draft");

  coordInput.value = "coordinator draft to keep";
  __slashPosts = [];
  ok = await executeChatCommandPaletteAction("help", "coordinator");
  __eq(ok, true, "palette help action dispatches the slash command");
  __eq(__slashPosts.length, 1, "palette help performs one coordinator-command POST");
  __eq(__slashPosts[0] && __slashPosts[0].body, { name: "help", text: "" },
    "palette help dispatches /help");
  __eq(coordInput.value, "coordinator draft to keep",
    "palette /help preserves the unrelated coordinator composer draft");

  __slashFail = true;
  sessionInput.value = "another precious draft";
  await executeChatCommandPaletteAction("undo", "session");
  __eq(sessionInput.value, "another precious draft",
    "palette slash failure does not overwrite an existing composer draft");
  __slashFail = false;

  // === 5. Opening the palette expands a collapsed chat frame =============
  const frame = document.getElementById("chat-frame");
  const section = document.getElementById("coordinator-chat-section");
  const bodyWrap = document.getElementById("coordinator-chat-body-wrap");
  const toggleBtn = document.getElementById("coordinator-chat-toggle-btn");
  const palette = document.getElementById("chat-command-palette");
  const search = document.getElementById("chat-command-palette-search");
  frame.className = "chat-collapsed";
  section.className = "chat-collapsed";
  bodyWrap.hidden = true;
  toggleBtn.textContent = "Show chat";
  toggleBtn.setAttribute("aria-expanded", "false");
  chatCommandPaletteState.open = false;

  globalThis.__focused = [];
  openChatCommandPalette("coordinator");
  __check(!frame.classList.contains("chat-collapsed"),
    "openChatCommandPalette removes chat-collapsed from #chat-frame");
  __check(!section.classList.contains("chat-collapsed"),
    "openChatCommandPalette removes chat-collapsed from #coordinator-chat-section");
  __eq(bodyWrap.hidden, false,
    "openChatCommandPalette unhides #coordinator-chat-body-wrap");
  __eq(toggleBtn.textContent, "Hide chat",
    "openChatCommandPalette updates #coordinator-chat-toggle-btn text to Hide chat");
  __eq(toggleBtn.getAttribute("aria-expanded"), "true",
    "openChatCommandPalette sets #coordinator-chat-toggle-btn aria-expanded=true");
  __eq(palette.hidden, false, "openChatCommandPalette shows the palette");
  __eq(chatCommandPaletteState.open, true, "openChatCommandPalette marks the palette open");
  __check(globalThis.__focused.indexOf("chat-command-palette-search") >= 0,
    "openChatCommandPalette focuses #chat-command-palette-search");
  __eq(search.getAttribute("aria-expanded"), "true",
    "openChatCommandPalette sets search combobox aria-expanded=true");

  // Existing open behaviour when the frame is already expanded is preserved.
  globalThis.__focused = [];
  openChatCommandPalette("coordinator");
  __eq(palette.hidden, false, "openChatCommandPalette keeps palette visible when already expanded");
  __check(globalThis.__focused.indexOf("chat-command-palette-search") >= 0,
    "openChatCommandPalette focuses search on repeat open");
  __eq(frame.classList.contains("chat-collapsed"), false,
    "openChatCommandPalette does not collapse an expanded frame");

  if (__fails.length) {
    for (const f of __fails) console.log("DOM_FAIL=" + f);
  } else {
    console.log("CHAT_TERMINAL_REVIEW_FIXES_DOM_OK");
  }
})().catch((e) => {
  console.log("DOM_FAIL=" + String((e && (e.stack || e.message)) || e).slice(0, 500));
});
"###;

fn run_pure_harness(js: &str, failures: &mut Vec<String>) {
    let (Some(palette_block), Some(history_block)) = (
        extract_marked_block(js, PALETTE_PURE_BEGIN, PALETTE_PURE_END),
        extract_marked_block(js, HISTORY_PURE_BEGIN, HISTORY_PURE_END),
    ) else {
        failures.push(
            "GET /app.js must define both `chat-command-palette-pure` and \
             `chat-prompt-history-pure` DOM-free helper blocks"
                .to_owned(),
        );
        return;
    };
    let script = format!("{palette_block}\n{history_block}\n{REVIEW_PURE_HARNESS_JS}\n");
    let path = unique_harness_path("pure");
    let Some(output) = run_js_harness(&script, &path) else {
        return;
    };
    if !output.contains("CHAT_TERMINAL_REVIEW_FIXES_PURE_OK") {
        let pure_fails: Vec<&str> = output
            .lines()
            .filter(|l| l.starts_with("PURE_FAIL="))
            .map(|l| &l["PURE_FAIL=".len()..])
            .collect();
        if pure_fails.is_empty() {
            failures.push(format!(
                "pure review-fixes harness failed to run cleanly; output:\n{}",
                snippet(&output)
            ));
        } else {
            for f in pure_fails {
                failures.push(format!("pure contract: {f}"));
            }
        }
    }
}

fn run_dom_harness(js: &str, failures: &mut Vec<String>) {
    let (Some(bind_coord), Some(bind_session)) = (
        js_wire_bind_statement_opt(js, "coordinatorChatInputEl"),
        js_wire_bind_statement_opt(js, "sessionChatInput"),
    ) else {
        failures.push(
            "wireEvents() must call bindChatComposerKeys for both \
             coordinatorChatInputEl and sessionChatInput"
                .to_owned(),
        );
        return;
    };
    let stripped = js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nsetupOpenInOpenCodeMenus();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let driver = REVIEW_DOM_DRIVER_TEMPLATE
        .replace("__WIRE_BIND_COORD__", bind_coord)
        .replace("__WIRE_BIND_SESSION__", bind_session);
    let script = format!("{DOM_STUB}\n{stripped}\n{driver}\n");
    let path = unique_harness_path("dom");
    let Some(output) = run_js_harness(&script, &path) else {
        return;
    };
    if !output.contains("CHAT_TERMINAL_REVIEW_FIXES_DOM_OK") {
        let dom_fails: Vec<&str> = output
            .lines()
            .filter(|l| l.starts_with("DOM_FAIL="))
            .map(|l| &l["DOM_FAIL=".len()..])
            .collect();
        if dom_fails.is_empty() {
            failures.push(format!(
                "DOM-stub behavioural harness failed to run cleanly; output:\n{}",
                snippet(&output)
            ));
        } else {
            for f in dom_fails {
                failures.push(format!("DOM behaviour: {f}"));
            }
        }
    }
}

#[tokio::test]
async fn chat_terminal_review_fixes_contract() {
    let app = test_app().await;
    let _html = get_ok_text(app.clone(), "/").await;
    let js = get_ok_text(app.clone(), "/app.js").await;
    let _css = get_ok_text(app, "/style.css").await;

    let mut failures: Vec<String> = Vec::new();
    run_pure_harness(&js, &mut failures);
    run_dom_harness(&js, &mut failures);

    assert!(
        failures.is_empty(),
        "chat terminal review fixes contract is not satisfied ({} failures):\n- {}",
        failures.len(),
        failures.join("\n- ")
    );
}

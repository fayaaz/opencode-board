//! RED-phase contract test for terminal-style chat keyboard parity in the
//! vanilla-JS embedded UI (additive to OPENCO-177/178 tab isolation and the
//! Ctrl+P chat command palette).
//!
//! Uses the repo's in-process Axum harness (`Config::for_test(<temp sqlite>)`
//! + `build_app` + `tower::ServiceExt::oneshot`, static assets fetched
//!   unauthenticated), a DOM-free pure-block harness (`node` with `gjs`
//!   fallback), and a DOM-stub behavioural harness executing the real served
//!   `static/app.js` with boot/wire/mount calls stripped.
//!
//! Implementer-facing contract pinned here:
//! - `static/index.html`: live `#coordinator-chat-hint` and
//!   `#session-chat-hint` visible text contains `Shift+Tab`, `Ctrl+P`,
//!   `Enter to send` and `Shift+Enter` (case-insensitively); `wireEvents`
//!   hint assignments keep the same guidance instead of restoring the old
//!   Enter-only text.
//! - `static/app.js` markers `// BEGIN chat-prompt-history-pure` …
//!   `// END chat-prompt-history-pure` with DOM-free helpers
//!   `chatPromptHistoryKey(scope)`, `chatPromptHistoryPush(history, key,
//!   prompt, limit)`, `chatPromptHistoryStep(state, key, entries, action,
//!   currentValue)` and `chatAgentCycleOptions(options, currentValue,
//!   direction)`.
//! - `CHAT_PROMPT_HISTORY_STORAGE_KEY = "opencode-board-chat-history"`,
//!   `chatPromptHistory`, `chatPromptHistoryState` (per-surface
//!   `{activeKey, browsing, index, draft}`),
//!   `loadChatPromptHistoryFromStorage`, `saveChatPromptHistory`,
//!   `recordChatPromptHistory(key, text)`, `resetChatPromptHistoryState(surface)`,
//!   `handleChatComposerHistoryKeydown(surface, event)`,
//!   `handleChatComposerAgentCycle(surface, event)`.
//! - Shift+Tab calls `preventDefault()`; on Coordinator Chat cycles enabled
//!   non-empty `#chat-agent-select` options and persists through the existing
//!   `chat-model-save-btn` / `/api/projects/{id}/coordinator-chat/settings`
//!   flow without sending; on a card-session tab shows an honest `setMessage`
//!   explanation (Coordinator-only / agent switching not available) and does
//!   not change the select or send `/session-prompt`.
//! - Up/Down/Escape navigate per-tab/session prompt history (same scope keys
//!   as drafts: `coordinator:<projectId>[:<coordinatorSessionId>]`,
//!   `session:<cardId>`), never when the slash/@ composer menu or command
//!   palette is open, never hijacking a non-empty composer that is not
//!   browsing; Escape/Down past newest restores the original draft; state
//!   resets on tab/project switch/close/restore.
//! - `README.md` documents Ctrl+P, Shift+Tab, Up/Down history and the footer
//!   hints.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

const HISTORY_PURE_BEGIN: &str = "// BEGIN chat-prompt-history-pure";
const HISTORY_PURE_END: &str = "// END chat-prompt-history-pure";
const HISTORY_STORAGE_KEY: &str = "opencode-board-chat-history";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-terminal-keyboard-ui-{}.sqlite",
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
    if trimmed.chars().count() > 1200 {
        format!("{}…", trimmed.chars().take(1200).collect::<String>())
    } else {
        trimmed.to_owned()
    }
}

fn missing_needles(region: &str, needles: &[&str]) -> Vec<String> {
    needles
        .iter()
        .copied()
        .filter(|n| !region.contains(n))
        .map(|n| format!("missing `{n}`"))
        .collect()
}

/// Return `<…>` tag carrying `id="<id>"` and its visible text until `</tag>`.
fn tag_with_id_and_text(body: &str, id: &str) -> (String, String) {
    let needle = format!("id=\"{id}\"");
    let pos = body.find(&needle).unwrap_or_else(|| {
        panic!("index.html should contain {needle} (live chat hint markup missing)")
    });
    let start = body[..pos]
        .rfind('<')
        .unwrap_or_else(|| panic!("tag carrying {needle} has no opening '<'"));
    let end_rel = body[pos..]
        .find('>')
        .unwrap_or_else(|| panic!("tag carrying {needle} has no closing '>'"));
    let tag_end = pos + end_rel + 1;
    let tag = body[start..tag_end].to_string();
    let close = format!(
        "</{}>",
        tag[1..]
            .split(|c: char| c.is_whitespace() || c == '>')
            .next()
            .unwrap_or("span")
            .to_lowercase()
    );
    let text_end = body[tag_end..]
        .find(&close)
        .map(|rel| tag_end + rel)
        .unwrap_or(tag_end);
    (tag, body[tag_end..text_end].trim().to_string())
}

/// Remove `<template …>…</template>` spans (inert cloned markup).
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

/// Extract `function <name>(...) { ... }` with brace matching that ignores
/// braces inside JS string literals and comments.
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

/// Extract the real `bindChatComposerKeys(...)` registration statement from
/// `wireEvents()` for the given input element so the DOM harness executes
/// the production keydown wiring rather than a hand-written substitute.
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

fn extract_pure_block(source: &str) -> Option<String> {
    let begin = source.find(HISTORY_PURE_BEGIN)?;
    let body_start = begin + HISTORY_PURE_BEGIN.len();
    let end_rel = source[body_start..].find(HISTORY_PURE_END)?;
    Some(source[body_start..body_start + end_rel].to_string())
}

fn window_from(body: &str, pos: usize, after: usize) -> &str {
    let mut end = (pos + after).min(body.len());
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[pos..end]
}

fn any_forward_window_contains_ci(
    body: &str,
    needle: &str,
    needles: &[&str],
    after: usize,
) -> bool {
    for (pos, _) in body.match_indices(needle) {
        let window = window_from(body, pos, after).to_lowercase();
        if needles.iter().all(|n| window.contains(&n.to_lowercase())) {
            return true;
        }
    }
    false
}

fn unique_harness_path(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_chat_terminal_keyboard_ui_{tag}_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

fn run_js_harness(script: &str, path: &Path) -> Option<String> {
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
// 1. DOM-free pure history + agent-cycle helpers under node / gjs
// ---------------------------------------------------------------------------

const HISTORY_PURE_HARNESS_JS: &str = r#"
(function () {
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }

  // -- history key scoping (consistent with draft keys) --------------------
  assertEq(chatPromptHistoryKey({ surface: "coordinator", projectId: "p1" }),
    "coordinator:p1", "coordinator key without session");
  assertEq(chatPromptHistoryKey({ surface: "coordinator", projectId: "p1", coordinatorSessionId: "s1" }),
    "coordinator:p1:s1", "coordinator key with session");
  assertEq(chatPromptHistoryKey({ surface: "session", cardId: "c1" }),
    "session:c1", "session key");
  assertEq(chatPromptHistoryKey({ surface: "coordinator" }), null, "missing project id");
  assertEq(chatPromptHistoryKey({ surface: "session", cardId: "" }), null, "missing card id");
  assertEq(chatPromptHistoryKey({ surface: "other", cardId: "c1" }), null, "unknown surface");

  // -- history push (blank ignored, capped, newest-last, new object) -------
  var h0 = {};
  var h1 = chatPromptHistoryPush(h0, "session:c1", "first", 3);
  assertEq(h0, {}, "push does not mutate input");
  assertEq(h1["session:c1"], ["first"], "first entry recorded");
  var h2 = chatPromptHistoryPush(h1, "session:c1", "   \n ", 3);
  assertEq(h2["session:c1"], ["first"], "blank prompt ignored");
  h2 = chatPromptHistoryPush(h2, "session:c1", "second", 3);
  h2 = chatPromptHistoryPush(h2, "session:c1", "third", 3);
  assertEq(h2["session:c1"], ["first", "second", "third"], "newest-last ordering");
  h2 = chatPromptHistoryPush(h2, "session:c1", "fourth", 3);
  assertEq(h2["session:c1"], ["second", "third", "fourth"], "cap drops oldest");
  assertEq(Object.keys(h2), ["session:c1"], "only the target scope is touched");
  assertEq(chatPromptHistoryPush({}, "k", "x")["k"], ["x"], "default cap works");

  // -- navigation state/step ----------------------------------------------
  var s0 = { activeKey: "", browsing: false, index: 0, draft: "" };
  var entries = ["first", "second", "third"];
  var r = chatPromptHistoryStep(s0, "session:c1", entries, "ArrowUp", "");
  assertEq(r.handled, true, "ArrowUp from empty composer is handled");
  assertEq(r.value, "third", "ArrowUp picks newest-last entry");
  assertEq(r.state.activeKey, "session:c1", "browsing state records key");
  assertEq(r.state.browsing, true, "browsing state is true");
  assertEq(r.state.index, 2, "browsing state records index");
  assertEq(r.state.draft, "", "browsing state saves original draft");

  var blocked = chatPromptHistoryStep(s0, "session:c1", entries, "ArrowUp", "typing");
  assertEq(blocked.handled, false, "non-empty composer not browsing is not hijacked");
  assertEq(blocked.value, "typing", "non-empty composer value untouched");
  assertEq(blocked.state.browsing, false, "browsing state unchanged when not hijacked");
  assertEq(blocked.state.activeKey, "", "activeKey unchanged when not hijacked");

  var dn0 = chatPromptHistoryStep(s0, "session:c1", entries, "ArrowDown", "");
  assertEq(dn0.handled, false, "ArrowDown while not browsing is unhandled");
  assertEq(dn0.value, "", "ArrowDown while not browsing leaves value");
  var es0 = chatPromptHistoryStep(s0, "session:c1", entries, "Escape", "");
  assertEq(es0.handled, false, "Escape while not browsing is unhandled");

  var r2 = chatPromptHistoryStep(r.state, "session:c1", entries, "ArrowUp", r.value);
  assertEq(r2.value, "second", "second ArrowUp goes older");
  assertEq(r2.state.index, 1, "index decremented");
  var r3 = chatPromptHistoryStep(r2.state, "session:c1", entries, "ArrowUp", r2.value);
  assertEq(r3.value, "first", "third ArrowUp reaches oldest");
  var r4 = chatPromptHistoryStep(r3.state, "session:c1", entries, "ArrowUp", r3.value);
  assertEq(r4.value, "first", "ArrowUp clamps at oldest");
  assertEq(r4.state.index, 0, "index clamps at 0");

  var d1 = chatPromptHistoryStep(r4.state, "session:c1", entries, "ArrowDown", r4.value);
  assertEq(d1.value, "second", "ArrowDown goes newer");
  var d2 = chatPromptHistoryStep(d1.state, "session:c1", entries, "ArrowDown", d1.value);
  assertEq(d2.value, "third", "ArrowDown reaches newest");
  var draftState = { activeKey: "session:c1", browsing: true, index: 2, draft: "MY DRAFT" };
  var d3 = chatPromptHistoryStep(draftState, "session:c1", entries, "ArrowDown", "third");
  assertEq(d3.handled, true, "ArrowDown past newest is handled");
  assertEq(d3.value, "MY DRAFT", "ArrowDown past newest restores draft");
  assertEq(d3.state.browsing, false, "browsing ends after draft restore");

  var esc = chatPromptHistoryStep(draftState, "session:c1", entries, "Escape", "third");
  assertEq(esc.handled, true, "Escape while browsing is handled");
  assertEq(esc.value, "MY DRAFT", "Escape restores draft");
  assertEq(esc.state.browsing, false, "browsing ends on Escape");

  var other = chatPromptHistoryStep(r.state, "session:c1", entries, "KeyX", r.value);
  assertEq(other.handled, false, "other keys are unhandled");
  assertEq(other.value, r.value, "other keys leave value unchanged");
  assertEq(other.state.browsing, r.state.browsing, "other keys leave browsing unchanged");
  assertEq(other.state.index, r.state.index, "other keys leave index unchanged");
  assertEq(other.state.draft, r.state.draft, "other keys leave draft unchanged");

  var empty = chatPromptHistoryStep(s0, "session:c1", [], "ArrowUp", "");
  assertEq(empty.handled, false, "empty history is unhandled");
  assertEq(empty.value, "", "empty history leaves value");

  var sw = chatPromptHistoryStep(r.state, "session:c2", ["other"], "ArrowUp", r.value);
  assertEq(sw.handled, false, "changing scope with non-empty composer is unhandled");
  var sw2 = chatPromptHistoryStep(r.state, "session:c2", ["other"], "ArrowUp", "");
  assertEq(sw2.value, "other", "new scope navigates its own entries");
  assertEq(sw2.state.activeKey, "session:c2", "new scope is recorded");
  assertEq(sw2.state.draft, "", "new scope has its own draft");

  // -- agent option cycling (wraps both ways, skips placeholder/disabled) --
  var opts = [
    { value: "", disabled: false },
    { value: "build", disabled: false },
    { value: "disabled-agent", disabled: true },
    { value: "plan", disabled: false },
    { value: "review", disabled: false }
  ];
  assertEq(chatAgentCycleOptions(opts, "", 1), "build", "forward from placeholder");
  assertEq(chatAgentCycleOptions(opts, "build", 1), "plan", "forward skips disabled");
  assertEq(chatAgentCycleOptions(opts, "plan", 1), "review", "forward to last");
  assertEq(chatAgentCycleOptions(opts, "review", 1), "build", "forward wraps to first");
  assertEq(chatAgentCycleOptions(opts, "", -1), "review", "backward from placeholder wraps");
  assertEq(chatAgentCycleOptions(opts, "plan", -1), "build", "backward skips disabled");
  assertEq(chatAgentCycleOptions(opts, "build", -1), "review", "backward wraps to last");
  assertEq(chatAgentCycleOptions(opts, "unknown", 1), "build", "unknown picks first");
  assertEq(chatAgentCycleOptions(opts, "unknown", -1), "review", "unknown backward picks last");
  assertEq(chatAgentCycleOptions([{ value: "", disabled: false }, { value: "x", disabled: true }], "", 1),
    null, "no enabled options");

  console.log("CHAT_PROMPT_HISTORY_PURE_OK");
})();
"#;

// ---------------------------------------------------------------------------
// 2. DOM-stub harness executing the real served static/app.js
// ---------------------------------------------------------------------------

const DOM_STUB: &str = r###"
const __store = {};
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
  focus() {}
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

const DOM_DRIVER_TEMPLATE: &str = r###"
(async function () {
  const __fails = [];
  function __check(ok, label) { if (!ok) __fails.push(label); }
  function __eq(actual, expected, label) {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
      __fails.push(label + " (expected " + JSON.stringify(expected) + ", got " + JSON.stringify(actual) + ")");
    }
  }
  function __key(el, key, shift) {
    const ev = {
      key: key, shiftKey: !!shift, ctrlKey: false, altKey: false, metaKey: false,
      isComposing: false, defaultPrevented: false,
      preventDefault: function () { this.defaultPrevented = true; },
      stopPropagation: function () {}
    };
    return el.fire("keydown", ev);
  }
  function __msg() { return __messages.length ? __messages[__messages.length - 1] : ""; }
  function __browsing(surface) {
    return !!(typeof chatPromptHistoryState !== "undefined" &&
      chatPromptHistoryState && chatPromptHistoryState[surface] &&
      chatPromptHistoryState[surface].browsing);
  }

  let __coordSends = 0;
  let __sessSends = 0;
  let __saveClicks = 0;
  let __settingsPuts = 0;
  let __sessionPromptPosts = 0;
  const __messages = [];
  submitCoordinatorChatForm = async function () { __coordSends += 1; };
  sendSessionChat = async function () { __sessSends += 1; };
  setMessage = function (text) { __messages.push(String(text || "")); };
  globalThis.fetch = async function (url, init) {
    const u = String(url || "");
    const method = String((init && init.method) || "GET").toUpperCase();
    if (u.indexOf("/coordinator-chat/settings") >= 0 && method === "PUT") __settingsPuts += 1;
    if (u.indexOf("/session-prompt") >= 0 && method === "POST") __sessionPromptPosts += 1;
    return { ok: true, status: 200, text: async () => "{}", json: async () => ({}) };
  };
  function __persisted() { return __saveClicks + __settingsPuts; }

  currentProjectId = "proj-a";
  isAllProjectsView = false;
  activeCoordinatorSessionId = "coord-sess-a";
  chatCommandPaletteState.open = false;

  const coordInput = document.getElementById("coordinator-chat-input");
  const sessionInput = document.getElementById("session-chat-input");
  const agentSelect = document.getElementById("chat-agent-select");
  const saveBtn = document.getElementById("chat-model-save-btn");
  for (const [v, label, disabled] of [
    ["", "(default: build)", false],
    ["build", "build", false],
    ["disabled-agent", "disabled-agent", true],
    ["plan", "plan", false],
    ["review", "review", false]
  ]) {
    const opt = document.createElement("option");
    opt.value = v;
    opt.textContent = label;
    opt.disabled = disabled;
    agentSelect.appendChild(opt);
  }
  agentSelect.value = "";
  saveBtn.addEventListener("click", () => { __saveClicks += 1; });

  // Execute the real keydown registration statements taken from wireEvents().
  var coordinatorChatInputEl = coordInput;
  var sessionChatInput = sessionInput;
  __WIRE_BIND_COORD__
  __WIRE_BIND_SESSION__

  chatTabsState = chatTabsStateInit();
  openChatTab({
    id: "tab-card-a", kind: "session", cardId: "card-a",
    title: "Card A", card: { id: "card-a", session_id: "s-a", title: "Card A" }
  });
  const keyCoordA = chatPromptHistoryKey({ surface: "coordinator", projectId: "proj-a", coordinatorSessionId: "coord-sess-a" });
  const keyCoordB = chatPromptHistoryKey({ surface: "coordinator", projectId: "proj-b", coordinatorSessionId: "coord-sess-b" });
  const keyCardA = chatPromptHistoryKey({ surface: "session", cardId: "card-a" });
  const keyCardB = chatPromptHistoryKey({ surface: "session", cardId: "card-b" });
  recordChatPromptHistory(keyCoordA, "A older");
  recordChatPromptHistory(keyCoordA, "A newer");
  recordChatPromptHistory(keyCoordB, "B_ONLY");
  recordChatPromptHistory(keyCardA, "CARD_A_1");
  recordChatPromptHistory(keyCardA, "CARD_A_2");
  recordChatPromptHistory(keyCardB, "CARD_B_ONLY");
  __check(!!__store["opencode-board-chat-history"], "prompt history persisted in localStorage under opencode-board-chat-history");

  // 1. Coordinator Up/Down/Escape and draft restore; no send.
  coordInput.value = "draft A";
  let ev = __key(coordInput, "ArrowUp", false);
  __check(!ev.defaultPrevented, "ArrowUp on non-empty coordinator composer (not browsing) is not hijacked");
  __eq(coordInput.value, "draft A", "non-empty coordinator composer keeps its text");
  coordInput.value = "";
  ev = __key(coordInput, "ArrowUp", false);
  __check(ev.defaultPrevented, "ArrowUp on empty coordinator composer calls preventDefault()");
  __eq(coordInput.value, "A newer", "coordinator ArrowUp selects newest-last history entry");
  __key(coordInput, "ArrowUp", false);
  __eq(coordInput.value, "A older", "coordinator ArrowUp continues older");
  __key(coordInput, "ArrowUp", false);
  __eq(coordInput.value, "A older", "coordinator ArrowUp clamps at oldest");
  __key(coordInput, "ArrowDown", false);
  __eq(coordInput.value, "A newer", "coordinator ArrowDown goes newer");
  ev = __key(coordInput, "ArrowDown", false);
  __check(ev.defaultPrevented, "coordinator ArrowDown past newest calls preventDefault()");
  __eq(coordInput.value, "draft A", "coordinator ArrowDown past newest restores original draft");
  __check(!__browsing("coordinator"), "coordinator browsing ends after draft restore");
  coordInput.value = "";
  __key(coordInput, "ArrowUp", false);
  __eq(coordInput.value, "A newer", "coordinator ArrowUp starts browsing again from an empty composer");
  ev = __key(coordInput, "Escape", false);
  __check(ev.defaultPrevented, "coordinator Escape calls preventDefault()");
  __eq(coordInput.value, "", "coordinator Escape restores original draft");
  __check(!__browsing("coordinator"), "coordinator browsing ends on Escape");
  coordInput.value = "draft A2";
  ev = __key(coordInput, "ArrowUp", false);
  __check(!ev.defaultPrevented, "ArrowUp on non-empty coordinator composer after Escape is not hijacked");
  __eq(coordInput.value, "draft A2", "non-empty coordinator composer keeps its text after Escape");
  __eq(__coordSends + __sessSends, 0, "history navigation never sends a message");

  // 2. Card session Up/Down/Escape and draft restore; no send. A non-empty
  //    composer is never hijacked (even right after opening the tab).
  sessionInput.value = "card draft";
  ev = __key(sessionInput, "ArrowUp", false);
  __check(!ev.defaultPrevented, "ArrowUp on non-empty session composer (not browsing) is not hijacked");
  __eq(sessionInput.value, "card draft", "non-empty session composer keeps its draft");
  __check(!__browsing("session"), "ArrowUp on non-empty session composer does not start browsing");
  sessionInput.value = "";
  __key(sessionInput, "ArrowUp", false);
  __eq(sessionInput.value, "CARD_A_2", "session ArrowUp selects newest-last entry");
  __key(sessionInput, "ArrowUp", false);
  __eq(sessionInput.value, "CARD_A_1", "session ArrowUp continues older");
  __key(sessionInput, "ArrowDown", false);
  __eq(sessionInput.value, "CARD_A_2", "session ArrowDown goes newer");
  __key(sessionInput, "ArrowDown", false);
  __eq(sessionInput.value, "", "session ArrowDown past newest restores the cleared draft");
  sessionInput.value = "card draft 2";
  __key(sessionInput, "ArrowUp", false);
  __key(sessionInput, "Escape", false);
  __eq(sessionInput.value, "card draft 2", "session Escape restores draft");
  __eq(__coordSends + __sessSends, 0, "session history navigation never sends");

  // 3. Menu / palette open gates.
  chatComposerMenus.coordinator.items = [{ label: "/compact", value: "/compact" }];
  chatComposerMenuEl("coordinator").hidden = false;
  coordInput.value = "";
  __key(coordInput, "ArrowUp", false);
  __eq(coordInput.value, "", "ArrowUp does not navigate history while slash/@ menu is open");
  __key(coordInput, "Escape", false);
  __check(!__browsing("coordinator"), "Escape closes the menu without entering history browsing");
  hideChatComposerMenu("coordinator");
  chatCommandPaletteState.open = true;
  __key(coordInput, "ArrowUp", false);
  __eq(coordInput.value, "", "ArrowUp does not navigate history while command palette is open");
  chatCommandPaletteState.open = false;

  // 4. Project/card scope isolation (no cross-project leaks).
  beginCoordinatorChatProjectSwitch();
  currentProjectId = "proj-b";
  activeCoordinatorSessionId = "coord-sess-b";
  coordInput.value = "";
  __key(coordInput, "ArrowUp", false);
  __check(coordInput.value.indexOf("A older") < 0 && coordInput.value.indexOf("A newer") < 0,
    "project B coordinator history must not leak project A entries");
  __eq(coordInput.value, "B_ONLY", "project B has its own coordinator history");
  beginCoordinatorChatProjectSwitch();
  currentProjectId = "proj-a";
  activeCoordinatorSessionId = "coord-sess-a";
  coordInput.value = "";
  __key(coordInput, "ArrowUp", false);
  __eq(coordInput.value, "A newer", "project A coordinator history survives switching away");
  __key(coordInput, "Escape", false);
  resetChatPromptHistoryState();

  openChatTab({
    id: "tab-card-b", kind: "session", cardId: "card-b",
    title: "Card B", card: { id: "card-b", session_id: "s-b", title: "Card B" }
  });
  sessionInput.value = "";
  __key(sessionInput, "ArrowUp", false);
  __check(sessionInput.value.indexOf("CARD_A") < 0, "card B session history must not leak card A entries");
  __eq(sessionInput.value, "CARD_B_ONLY", "card B has its own session history");
  activateChatTab("tab-card-a");
  sessionInput.value = "";
  __key(sessionInput, "ArrowUp", false);
  __eq(sessionInput.value, "CARD_A_2", "card A session history survives switching away");
  __key(sessionInput, "Escape", false);

  // 5. Browsing state resets on tab/project switch, close and restore.
  coordInput.value = "";
  __key(coordInput, "ArrowUp", false);
  __check(__browsing("coordinator"), "coordinator browsing is active before project switch");
  beginCoordinatorChatProjectSwitch();
  __check(!__browsing("coordinator"), "browsing state resets on project switch");
  sessionInput.value = "";
  __key(sessionInput, "ArrowUp", false);
  __check(__browsing("session"), "session browsing is active before tab switch");
  activateChatTab("tab-card-b");
  __check(!__browsing("session"), "browsing state resets on tab switch");
  __key(sessionInput, "ArrowUp", false);
  __check(__browsing("session"), "session browsing is active before close");
  closeChatTab("tab-card-b");
  __check(!__browsing("session"), "browsing state resets on tab close");
  sessionInput.value = "";
  __key(sessionInput, "ArrowUp", false);
  __check(__browsing("session"), "session browsing is active before restore");
  restoreActiveChatTab();
  __check(!__browsing("session"), "browsing state resets on restoreActiveChatTab");

  // 6. Shift+Tab cycles agents on Coordinator Chat, persists, never sends.
  agentSelect.value = "";
  const sendsBeforeCycle = __coordSends + __sessSends;
  const savesBeforeCycle = __saveClicks;
  ev = __key(coordInput, "Tab", true);
  __check(ev.defaultPrevented, "Shift+Tab in coordinator composer calls preventDefault()");
  __eq(agentSelect.value, "build", "Shift+Tab cycles from placeholder to first enabled agent");
  __check(__persisted() > savesBeforeCycle, "Shift+Tab persists the agent through the existing save flow");
  __eq(__coordSends + __sessSends, sendsBeforeCycle, "Shift+Tab does not send a coordinator message");
  __key(coordInput, "Tab", true);
  __eq(agentSelect.value, "plan", "Shift+Tab skips disabled agent options");
  __key(coordInput, "Tab", true);
  __eq(agentSelect.value, "review", "Shift+Tab reaches the last enabled agent");
  __key(coordInput, "Tab", true);
  __eq(agentSelect.value, "build", "Shift+Tab wraps to the first enabled agent");
  __check(__msg().toLowerCase().indexOf("agent") >= 0, "Shift+Tab shows an agent status message");

  // 7. Shift+Tab on a card session is an honest no-op: no select change,
  //    no save, no /session-prompt, and an honest message.
  const agentBeforeSession = agentSelect.value;
  const savesBeforeSession = __saveClicks;
  const sendsBeforeSession = __coordSends + __sessSends;
  ev = __key(sessionInput, "Tab", true);
  __check(ev.defaultPrevented, "Shift+Tab in session composer calls preventDefault()");
  __eq(agentSelect.value, agentBeforeSession, "Shift+Tab on card session never alters #chat-agent-select");
  __eq(__persisted(), savesBeforeSession, "Shift+Tab on card session never triggers model save");
  __eq(__coordSends + __sessSends + __sessionPromptPosts, sendsBeforeSession, "Shift+Tab on card session never sends a message");
  __check(__msg().toLowerCase().indexOf("coordinator") >= 0 &&
    __msg().toLowerCase().indexOf("agent") >= 0,
    "Shift+Tab on card session shows an honest Coordinator-only agent explanation");

  if (__fails.length) {
    for (const f of __fails) console.log("DOM_FAIL=" + f);
  } else {
    console.log("CHAT_TERMINAL_KEYBOARD_DOM_OK");
  }
})().catch((e) => {
  console.log("DOM_FAIL=" + String((e && (e.stack || e.message)) || e).slice(0, 400));
});
"###;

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
    let driver = DOM_DRIVER_TEMPLATE
        .replace("__WIRE_BIND_COORD__", bind_coord)
        .replace("__WIRE_BIND_SESSION__", bind_session);
    let script = format!("{DOM_STUB}\n{stripped}\n{driver}\n");
    let path = unique_harness_path("dom");
    let Some(output) = run_js_harness(&script, &path) else {
        return;
    };
    if !output.contains("CHAT_TERMINAL_KEYBOARD_DOM_OK") {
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

fn run_pure_harness(block: &str, failures: &mut Vec<String>) {
    let script = format!("{block}\n{HISTORY_PURE_HARNESS_JS}\n");
    let path = unique_harness_path("pure");
    let Some(output) = run_js_harness(&script, &path) else {
        return;
    };
    if !output.contains("CHAT_PROMPT_HISTORY_PURE_OK") {
        failures.push(format!(
            "chat-prompt-history-pure harness failed; output:\n{}",
            snippet(&output)
        ));
    }
}

#[tokio::test]
async fn chat_terminal_keyboard_parity_contract() {
    let app = test_app().await;
    let html = get_ok_text(app.clone(), "/").await;
    let js = get_ok_text(app.clone(), "/app.js").await;
    let css = get_ok_text(app, "/style.css").await;
    let readme = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md"))
        .expect("README.md should be readable from the repo root");

    let mut failures: Vec<String> = Vec::new();

    // ------------------------------------------------------------------
    // 1. Composer footer hints (live index.html + wireEvents assignments)
    // ------------------------------------------------------------------
    let live = strip_template_content(&html);
    for hint_id in ["coordinator-chat-hint", "session-chat-hint"] {
        let needle = format!("id=\"{hint_id}\"");
        let count = live.matches(&needle).count();
        if count != 1 {
            failures.push(format!(
                "index.html should contain exactly one live {needle}, found {count}"
            ));
            continue;
        }
        let (_tag, text) = tag_with_id_and_text(&live, hint_id);
        let lower = text.to_lowercase();
        for phrase in ["shift+tab", "ctrl+p", "enter to send", "shift+enter"] {
            if !lower.contains(phrase) {
                failures.push(format!(
                    "live #{hint_id} visible text should contain {phrase:?}; text was {text:?}"
                ));
            }
        }
    }
    if let Some(wire) = js_function_body_opt(&js, "wireEvents") {
        for hint_id in ["coordinator-chat-hint", "session-chat-hint"] {
            let anchor = format!("$(\"{hint_id}\")");
            if !any_forward_window_contains_ci(
                wire,
                &anchor,
                &[
                    "textContent",
                    "shift+tab",
                    "ctrl+p",
                    "enter to send",
                    "shift+enter",
                ],
                600,
            ) {
                failures.push(format!(
                    "wireEvents assignment near {anchor} must keep terminal key hints \
                     (Shift+Tab, Ctrl+P) alongside Enter to send / Shift+Enter"
                ));
            }
        }
    } else {
        failures.push("GET /app.js should define wireEvents()".to_owned());
    }

    // ------------------------------------------------------------------
    // 2. DOM-free pure block + executable contract
    // ------------------------------------------------------------------
    match extract_pure_block(&js) {
        Some(block) => {
            for m in missing_needles(
                &block,
                &[
                    "function chatPromptHistoryKey(",
                    "function chatPromptHistoryPush(",
                    "function chatPromptHistoryStep(",
                    "function chatAgentCycleOptions(",
                ],
            ) {
                failures.push(format!("chat-prompt-history-pure block: {m}"));
            }
            run_pure_harness(&block, &mut failures);
        }
        None => failures.push(format!(
            "static/app.js must define the DOM-free block delimited by \
             `{HISTORY_PURE_BEGIN}` and `{HISTORY_PURE_END}`"
        )),
    }

    // ------------------------------------------------------------------
    // 3. Static wiring: storage, recording, reset, handlers, Shift+Tab
    // ------------------------------------------------------------------
    for m in missing_needles(
        &js,
        &[
            HISTORY_STORAGE_KEY,
            "CHAT_PROMPT_HISTORY_STORAGE_KEY",
            "chatPromptHistory",
            "chatPromptHistoryState",
            "loadChatPromptHistoryFromStorage",
            "saveChatPromptHistory",
            "recordChatPromptHistory(",
            "resetChatPromptHistoryState(",
            "handleChatComposerHistoryKeydown(",
            "handleChatComposerAgentCycle(",
        ],
    ) {
        failures.push(format!("GET /app.js: {m}"));
    }
    if js.matches("loadChatPromptHistoryFromStorage()").count() < 2 {
        failures.push(
            "GET /app.js must call loadChatPromptHistoryFromStorage() at startup \
             (not only define it)"
                .to_owned(),
        );
    }

    for (func, needles) in [
        (
            "bindChatComposerKeys",
            &[
                "handleChatComposerHistoryKeydown",
                "handleChatComposerAgentCycle",
                "preventDefault()",
            ][..],
        ),
        (
            "handleChatComposerHistoryKeydown",
            &[
                "chatCommandPaletteState.open",
                "chatComposerMenus",
                "chatPromptHistoryStep",
                "preventDefault()",
                "ArrowUp",
                "ArrowDown",
                "Escape",
            ][..],
        ),
        (
            "handleChatComposerAgentCycle",
            &[
                "shiftKey",
                "Tab",
                "preventDefault()",
                "chatAgentCycleOptions",
                "chat-agent-select",
                "setMessage",
                "coordinator",
                "session",
            ][..],
        ),
    ] {
        if let Some(body) = js_function_body_opt(&js, func) {
            for m in missing_needles(body, needles) {
                failures.push(format!("{func}: {m}"));
            }
            if func == "handleChatComposerAgentCycle"
                && !body.contains("chat-model-save-btn")
                && !body.contains("/coordinator-chat/settings")
            {
                failures.push(
                    "handleChatComposerAgentCycle: must persist via chat-model-save-btn \
                     or the existing /coordinator-chat/settings save flow"
                        .to_owned(),
                );
            }
        } else {
            failures.push(format!("GET /app.js should define {func}()"));
        }
    }

    for (func, needle) in [
        ("submitCoordinatorChatForm", "recordChatPromptHistory("),
        ("sendSessionChat", "recordChatPromptHistory("),
        ("restoreActiveChatTab", "resetChatPromptHistoryState("),
        (
            "beginCoordinatorChatProjectSwitch",
            "resetChatPromptHistoryState(",
        ),
        ("activateChatTab", "resetChatPromptHistoryState("),
        ("closeChatTab", "resetChatPromptHistoryState("),
    ] {
        match js_function_body_opt(&js, func) {
            Some(body) if !body.contains(needle) => {
                failures.push(format!("{func}() should call {needle}"));
            }
            None => failures.push(format!("GET /app.js should define {func}()")),
            _ => {}
        }
    }

    // CSS additions (key-hint styling, if any) must live near chat rules,
    // not be appended after unrelated trailing sections.
    let frame_pos = css
        .find(".chat-frame")
        .unwrap_or_else(|| panic!("style.css should keep .chat-frame chat rules"));
    let later_marker = css
        .find("/* Board search + label/agent filters")
        .expect("style.css should keep the later board filter section marker");
    for (idx, _) in css.match_indices("chat-key-hint") {
        if !(frame_pos < idx && idx < later_marker) {
            failures.push(
                "new chat key-hint CSS must sit near the #chat-frame / chat rules, \
                 not after unrelated trailing sections"
                    .to_owned(),
            );
            break;
        }
    }

    // ------------------------------------------------------------------
    // 4. DOM-stub behavioural harness (real served static/app.js)
    // ------------------------------------------------------------------
    run_dom_harness(&js, &mut failures);

    // ------------------------------------------------------------------
    // 5. README documentation contract (case-insensitive)
    // ------------------------------------------------------------------
    for (anchor, phrases, window) in [
        ("ctrl+p", &["command palette", "esc"][..], 550),
        ("shift+tab", &["agent", "coordinator chat"][..], 550),
        ("shift+tab", &["card session", "not"][..], 650),
        (
            "prompt history",
            &["up", "down", "escape", "draft"][..],
            650,
        ),
        (
            "enter to send",
            &["shift+enter", "shift+tab", "ctrl+p"][..],
            450,
        ),
    ] {
        if !any_forward_window_contains_ci(&readme, anchor, phrases, window) {
            failures.push(format!(
                "README.md should document {anchor:?} together with {phrases:?} \
                 within {window} characters (chat keyboard shortcuts section)"
            ));
        }
    }
    if !any_forward_window_contains_ci(&readme, "tui", &["command", "palette"], 550) {
        failures.push(
            "README.md should explain which chat shortcuts are TUI-only honestly \
             alongside the command palette"
                .to_owned(),
        );
    }

    assert!(
        failures.is_empty(),
        "chat terminal keyboard parity contract is not satisfied ({} missing):\n- {}",
        failures.len(),
        failures.join("\n- ")
    );
}

// Minimal fake DOM + tiny HTML parser for the cycle-2 chat tool-group DOM
// harness (tests/chat_tool_group_dom.rs). Unlike the simpler stubs elsewhere in
// tests/, this one parses the HTML strings produced by static/app.js into a
// real element tree, so `sessionMessageElement`, `patchChatMessageList`,
// `captureOpenDetails`, `restoreOpenDetails` and `rebindChatCopy` can be
// driven for real under `gjs` or `node` with no external dependencies.
//
// Concatenated by tests/chat_tool_group_dom.rs as:
//   GLOBAL_SECTION + FIXTURE + stub + stripped static/app.js + checks

(function () {
  var VOID = new Set(["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"]);
  function camelData(name) { return String(name).replace(/-([a-z])/g, function (_, c) { return c.toUpperCase(); }); }
  function dashData(name) { return String(name).replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); }); }
  function decodeEntities(s) {
    return String(s == null ? "" : s)
      .replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"')
      .replace(/&#39;/g, "'").replace(/&apos;/g, "'").replace(/&amp;/g, "&");
  }
  function escapeText(s) {
    return String(s == null ? "" : s)
      .replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  }
  function escapeAttr(s) { return escapeText(s).replace(/"/g, "&quot;"); }

  function parseSelectorPart(part) {
    var s = String(part || "").trim();
    var tag = null, id = null, classes = [], attrs = [];
    var tagM = s.match(/^([a-zA-Z][\w-]*|\*)/);
    if (tagM && tagM[1] !== "*") { tag = tagM[1].toUpperCase(); s = s.slice(tagM[1].length); }
    else if (tagM) s = s.slice(1);
    var re = /\.([\w-]+)|#([\w-]+)|\[\s*([^\]\s=~|^$*]+)(?:\s*([~|^$*]?=)\s*(?:"([^"]*)"|'([^']*)'|([^\]\s]+)))?\s*\]/g;
    var m;
    while ((m = re.exec(s)) !== null) {
      if (m[1]) classes.push(m[1]);
      else if (m[2]) id = m[2];
      else if (m[3]) attrs.push({ name: m[3], op: m[4] || null, value: m[5] !== undefined ? m[5] : (m[6] !== undefined ? m[6] : (m[7] !== undefined ? m[7] : null)) });
    }
    return { tag: tag, id: id, classes: classes, attrs: attrs };
  }
  function matchesParsed(el, parsed) {
    if (!el || el.tagName === "#TEXT" || el.tagName === "#FRAGMENT") return false;
    if (parsed.tag && el.tagName !== parsed.tag) return false;
    if (parsed.id && el.id !== parsed.id) return false;
    for (var i = 0; i < parsed.classes.length; i++) {
      if (!el.classList.contains(parsed.classes[i])) return false;
    }
    for (var j = 0; j < parsed.attrs.length; j++) {
      var a = parsed.attrs[j];
      var actual = el.getAttribute(a.name);
      if (a.value === null) { if (actual === null) return false; }
      else if (a.op === "=") { if (actual !== decodeEntities(a.value)) return false; }
      else if (!actual || actual.indexOf(decodeEntities(a.value)) === -1) return false;
    }
    return true;
  }
  function walk(el, out) {
    var kids = el.children || [];
    for (var i = 0; i < kids.length; i++) { out.push(kids[i]); walk(kids[i], out); }
    return out;
  }
  function serialize(el) {
    if (el.tagName === "#TEXT" || el.tagName === "#FRAGMENT") return escapeText(el._text || "");
    var tag = el.tagName.toLowerCase();
    var parts = ["<" + tag];
    if (el.id) parts.push(' id="' + escapeAttr(el.id) + '"');
    if (el.className) parts.push(' class="' + escapeAttr(el.className) + '"');
    var emitted = { id: true, class: true };
    Object.keys(el._attrs || {}).forEach(function (k) {
      if (emitted[k] || String(k).indexOf("data-") === 0) return;
      emitted[k] = true;
      parts.push(" " + k + '="' + escapeAttr(el._attrs[k]) + '"');
    });
    Object.keys(el.dataset || {}).forEach(function (k) {
      var name = "data-" + dashData(k);
      if (emitted[name]) return;
      emitted[name] = true;
      parts.push(" " + name + '="' + escapeAttr(el.dataset[k]) + '"');
    });
    if (el.open) parts.push(" open");
    parts.push(">");
    if (el.children && el.children.length) {
      el.children.forEach(function (c) { parts.push(serialize(c)); });
    } else if (el._text) {
      parts.push(escapeText(el._text));
    }
    parts.push("</" + tag + ">");
    return parts.join("");
  }
  function parseHtmlInto(html, parent) {
    var stack = [parent];
    var re = /<\/([a-zA-Z][\w-]*)\s*>|<([a-zA-Z][\w-]*)([^>]*)>|([^<]+)/g;
    var m;
    while ((m = re.exec(html)) !== null) {
      var top = stack[stack.length - 1];
      if (m[1]) {
        var want = m[1].toUpperCase();
        for (var i = stack.length - 1; i >= 1; i--) {
          if (stack[i].tagName.toUpperCase() === want) { stack.length = i; break; }
        }
      } else if (m[2]) {
        var el = new FakeEl(m[2]);
        var attrs = m[3] || "";
        var attrRe = /([a-zA-Z_:][\w:.-]*)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?/g;
        var am;
        while ((am = attrRe.exec(attrs)) !== null) {
          var v = am[2] !== undefined ? am[2] : (am[3] !== undefined ? am[3] : (am[4] !== undefined ? am[4] : ""));
          el.setAttribute(am[1], decodeEntities(v));
        }
        if (/[\s]open(?:\s*=\s*(?:""|"open"|'open'))?\s*$/i.test(attrs) || /(?:^|\s)open(?:\s*=\s*(?:""|"open"|'open'))?(?=\s|$)/i.test(attrs)) {
          el.open = true;
        }
        top.appendChild(el);
        if (!VOID.has(el.tagName) && !/\/>$/.test(m[0])) stack.push(el);
      } else if (m[4]) {
        top._text += decodeEntities(m[4]);
      }
    }
  }

  function FakeEl(tag) {
    this.tagName = String(tag || "div").toUpperCase();
    this.id = "";
    this.className = "";
    this._attrs = {};
    this.dataset = {};
    this.children = [];
    this.parentNode = null;
    this.parentElement = null;
    this._text = "";
    this._html = "";
    this.hidden = false;
    this.open = false;
    this.value = "";
    this.type = "";
    this.title = "";
    this.disabled = false;
    this.style = {};
    this.scrollTop = 0;
    this.scrollHeight = 0;
    this.clientHeight = 0;
    this._listeners = {};
    this.chatCopyBound = false;
    var self = this;
    this.classList = {
      add: function () { for (var i = 0; i < arguments.length; i++) { var c = String(arguments[i]); if (c && !self.classList.contains(c)) self.className = (self.className + " " + c).trim(); } },
      remove: function () { for (var i = 0; i < arguments.length; i++) { var c = String(arguments[i]); self.className = self.className.split(/\s+/).filter(function (x) { return x && x !== c; }).join(" "); } },
      toggle: function (c, force) {
        if (force === true) { self.classList.add(c); return true; }
        if (force === false) { self.classList.remove(c); return false; }
        if (self.classList.contains(c)) { self.classList.remove(c); return false; }
        self.classList.add(c); return true;
      },
      contains: function (c) { return String(self.className || "").split(/\s+/).indexOf(String(c)) !== -1; },
    };
  }
  Object.defineProperty(FakeEl.prototype, "textContent", {
    get: function () {
      return (this._text || "") + this.children.map(function (c) { return c.textContent || ""; }).join("");
    },
    set: function (v) {
      this._text = String(v == null ? "" : v);
      this.children.forEach(function (c) { c.parentNode = null; c.parentElement = null; });
      this.children = [];
    },
  });
  Object.defineProperty(FakeEl.prototype, "innerHTML", {
    get: function () {
      if (this.children && this.children.length) return this.children.map(serialize).join("");
      return this._html || escapeText(this._text || "");
    },
    set: function (v) {
      this._html = String(v == null ? "" : v);
      this.children.forEach(function (c) { c.parentNode = null; c.parentElement = null; });
      this.children = [];
      this._text = "";
      if (this._html) parseHtmlInto(this._html, this);
    },
  });
  Object.defineProperty(FakeEl.prototype, "outerHTML", { get: function () { return serialize(this); } });
  Object.defineProperty(FakeEl.prototype, "firstElementChild", {
    get: function () {
      for (var i = 0; i < this.children.length; i++) if (this.children[i].tagName !== "#TEXT") return this.children[i];
      return null;
    },
  });
  Object.defineProperty(FakeEl.prototype, "firstChild", { get: function () { return this.children.length ? this.children[0] : null; } });
  Object.defineProperty(FakeEl.prototype, "lastElementChild", {
    get: function () {
      for (var i = this.children.length - 1; i >= 0; i--) if (this.children[i].tagName !== "#TEXT") return this.children[i];
      return null;
    },
  });
  Object.defineProperty(FakeEl.prototype, "nextSibling", {
    get: function () {
      if (!this.parentNode) return null;
      var i = this.parentNode.children.indexOf(this);
      return i >= 0 && i + 1 < this.parentNode.children.length ? this.parentNode.children[i + 1] : null;
    },
  });
  FakeEl.prototype._detach = function () {
    if (this.parentNode) {
      var i = this.parentNode.children.indexOf(this);
      if (i >= 0) this.parentNode.children.splice(i, 1);
      this.parentNode = null;
      this.parentElement = null;
    }
  };
  FakeEl.prototype.appendChild = function (child) {
    if (!child) return child;
    if (child.tagName === "#FRAGMENT") { child.children.slice().forEach(this.appendChild.bind(this)); return child; }
    child._detach();
    child.parentNode = this;
    child.parentElement = this;
    this.children.push(child);
    return child;
  };
  FakeEl.prototype.insertBefore = function (child, ref) {
    if (!child || child === ref) return child;
    if (child.tagName === "#FRAGMENT") { child.children.slice().forEach(function (c) { this.insertBefore(c, ref); }, this); return child; }
    child._detach();
    child.parentNode = this;
    child.parentElement = this;
    if (!ref) { this.children.push(child); return child; }
    var i = this.children.indexOf(ref);
    if (i < 0) this.children.push(child); else this.children.splice(i, 0, child);
    return child;
  };
  FakeEl.prototype.prepend = function (child) { return this.insertBefore(child, this.children.length ? this.children[0] : null); };
  FakeEl.prototype.removeChild = function (child) { child._detach(); return child; };
  FakeEl.prototype.remove = function () { this._detach(); };
  FakeEl.prototype.setAttribute = function (k, v) {
    var name = String(k), val = String(v);
    this._attrs[name] = val;
    if (name === "class") this.className = val;
    else if (name === "id") this.id = val;
    else if (name.indexOf("data-") === 0) this.dataset[camelData(name.slice(5))] = val;
  };
  FakeEl.prototype.getAttribute = function (k) {
    var name = String(k);
    if (name === "class") return this.className || this._attrs[name] || null;
    if (name === "id") return this.id || this._attrs[name] || null;
    if (name.indexOf("data-") === 0) {
      var key = camelData(name.slice(5));
      if (this.dataset[key] !== undefined) return String(this.dataset[key]);
    }
    return this._attrs[name] !== undefined ? this._attrs[name] : null;
  };
  FakeEl.prototype.hasAttribute = function (k) { return this.getAttribute(k) !== null; };
  FakeEl.prototype.removeAttribute = function (k) {
    delete this._attrs[k];
    if (k === "class") this.className = "";
    else if (k === "id") this.id = "";
    else if (String(k).indexOf("data-") === 0) delete this.dataset[camelData(String(k).slice(5))];
  };
  FakeEl.prototype.addEventListener = function (t, fn) { (this._listeners[t] = this._listeners[t] || []).push(fn); };
  FakeEl.prototype.removeEventListener = function () {};
  FakeEl.prototype.click = function () {
    var ev = { type: "click", target: this, currentTarget: this, preventDefault: function () {}, stopPropagation: function () {} };
    var fns = (this._listeners.click || []).slice();
    var res;
    fns.forEach(function (f) { res = f(ev); });
    return res;
  };
  FakeEl.prototype.focus = function () {};
  FakeEl.prototype.blur = function () {};
  FakeEl.prototype.select = function () {};
  FakeEl.prototype.scrollIntoView = function () {};
  FakeEl.prototype.closest = function (sel) {
    var parsed = parseSelectorPart(sel), el = this;
    while (el) { if (matchesParsed(el, parsed)) return el; el = el.parentNode; }
    return null;
  };
  FakeEl.prototype.querySelectorAll = function (sel) {
    var out = [];
    if (!sel) return out;
    String(sel).split(",").forEach(function (raw) {
      var part = raw.trim();
      if (!part) return;
      var direct = false;
      if (part.indexOf(":scope") === 0) {
        direct = true;
        part = part.replace(/^:scope\s*>\s*/, "").replace(/^:scope\s+/, "");
      }
      var segs = part.split(/\s*>\s*|\s+/).filter(Boolean);
      if (segs.length > 1) part = segs[segs.length - 1];
      var parsed = parseSelectorPart(part);
      var pool = direct ? this.children.slice() : walk(this, []);
      pool.forEach(function (el) { if (matchesParsed(el, parsed) && out.indexOf(el) < 0) out.push(el); });
    }, this);
    return out;
  };
  FakeEl.prototype.querySelector = function (sel) { var r = this.querySelectorAll(sel); return r.length ? r[0] : null; };

  var byId = {};
  var docListeners = {};
  var report = typeof printerr === "function" ? printerr : (s) => console.error(s);
  var printOut = typeof print === "function" ? print : (s) => console.log(s);
  var clipboardWrites = [];
  globalThis.__harness = {
    FakeEl: FakeEl,
    byId: byId,
    clipboardWrites: clipboardWrites,
    print: printOut,
    report: report,
    reset: function () {
      Object.keys(byId).forEach(function (k) { delete byId[k]; });
      clipboardWrites.length = 0;
    },
  };
  globalThis.document = {
    getElementById: function (id) {
      if (!byId[id]) { byId[id] = new FakeEl("div"); byId[id].id = id; }
      return byId[id];
    },
    createElement: function (tag) { return new FakeEl(tag); },
    createTextNode: function (t) { var n = new FakeEl("#text"); n._text = String(t == null ? "" : t); return n; },
    createDocumentFragment: function () { return new FakeEl("#fragment"); },
    querySelector: function (sel) { var r = document.querySelectorAll(sel); return r.length ? r[0] : null; },
    querySelectorAll: function (sel) {
      var out = [];
      Object.keys(byId).forEach(function (k) { byId[k].querySelectorAll(sel).forEach(function (el) { if (out.indexOf(el) < 0) out.push(el); }); });
      return out;
    },
    addEventListener: function (t, f) { (docListeners[t] = docListeners[t] || []).push(f); },
    removeEventListener: function () {},
    body: new FakeEl("body"),
    documentElement: new FakeEl("html"),
    activeElement: null,
    execCommand: function () { return true; },
  };
  try { globalThis.window = globalThis; } catch (e) { /* gjs module scope */ }
  try { globalThis.localStorage = { getItem: function () { return null; }, setItem: function () {}, removeItem: function () {} }; } catch (e) {}
  try {
    globalThis.navigator = {
      userAgent: "harness",
      clipboard: { writeText: function (t) { clipboardWrites.push(String(t)); return Promise.resolve(); } },
    };
  } catch (e) {
    if (globalThis.navigator && globalThis.navigator.clipboard) {
      globalThis.navigator.clipboard.writeText = function (t) { clipboardWrites.push(String(t)); return Promise.resolve(); };
    }
  }
  try { globalThis.location = { protocol: "http:", host: "board.test", href: "http://board.test/" }; } catch (e) {}
  globalThis.WebSocket = function () { this.readyState = 0; this.close = function () {}; };
  globalThis.fetch = async function () { throw new Error("unexpected real fetch in harness"); };
  globalThis.setTimeout = function () { return 1; };
  globalThis.clearTimeout = function () {};
  globalThis.setInterval = function () { return 1; };
  globalThis.clearInterval = function () {};
  globalThis.requestAnimationFrame = function (fn) { if (typeof fn === "function") fn(); return 1; };
  globalThis.cancelAnimationFrame = function () {};
  globalThis.getComputedStyle = function () { return { getPropertyValue: function () { return ""; } }; };
  globalThis.matchMedia = function () { return { matches: false, addEventListener: function () {} }; };
  globalThis.ResizeObserver = function () { return { observe: function () {}, disconnect: function () {} }; };
  globalThis.IntersectionObserver = function () { return { observe: function () {}, disconnect: function () {} }; };
  globalThis.NodeFilter = { SHOW_TEXT: 4, FILTER_ACCEPT: 1, FILTER_REJECT: 3 };
  globalThis.marked = undefined;
})();

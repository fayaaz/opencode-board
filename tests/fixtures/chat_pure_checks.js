// Pure-function checks for the shared chat transcript.
//
// This file is concatenated by tests/chat_transcript_perf.rs after the pure
// regions extracted from static/app.js (markdown renderer + incremental patch
// decisions), the `escapeHtml` shim and the `FIXTURE` long transcript. It runs
// under gjs (or node) without a DOM, so it guards real behaviour and measured
// scaling instead of grepping for helper names.

(function () {
  const reportError = typeof printerr === "function" ? printerr : (s) => console.error(s);
  const reportOk = typeof print === "function" ? print : (s) => console.log(s);
  const failures = [];

  function check(name, condition, detail) {
    if (!condition) failures.push(name + (detail ? " (" + detail + ")" : ""));
  }

  function includes(name, haystack, needle) {
    check(name, String(haystack).indexOf(needle) !== -1, "missing " + JSON.stringify(needle));
  }

  const messages = FIXTURE.messages || [];
  check("fixture is multi-hundred messages", messages.length >= 300, "got " + messages.length);

  // 1. Incremental patching never re-renders unchanged messages.
  const pairs = messages.map((m, i) => ({ key: "m" + i, sig: JSON.stringify(m) }));

  let plan = chatPatchDecisions(pairs, pairs);
  check(
    "an unchanged transcript reuses every message",
    plan.decisions.length === pairs.length && plan.decisions.every((d) => d.action === "reuse"),
    JSON.stringify(plan.decisions.filter((d) => d.action !== "reuse").slice(0, 3))
  );
  check("an unchanged transcript removes nothing", plan.remove.length === 0);

  const oneChanged = pairs.map((p, i) => (i === 150 ? { key: p.key, sig: p.sig + "-changed" } : p));
  plan = chatPatchDecisions(pairs, oneChanged);
  check("exactly one message updates", plan.decisions.filter((d) => d.action === "update").length === 1);
  check("the other messages are reused", plan.decisions.filter((d) => d.action === "reuse").length === pairs.length - 1);
  check("a changed message is not added", plan.decisions.filter((d) => d.action === "add").length === 0);

  plan = chatPatchDecisions(pairs, pairs.concat([{ key: "m-new", sig: "new" }]));
  check("appending adds exactly one message", plan.decisions.filter((d) => d.action === "add").length === 1);
  check("appending reuses the rest", plan.decisions.filter((d) => d.action === "reuse").length === pairs.length);

  plan = chatPatchDecisions(pairs, pairs.slice(0, pairs.length - 1));
  check("dropping the tail removes exactly one message", plan.remove.length === 1);

  const sigs = messages.map((m) => JSON.stringify(m));
  check("unchanged message nodes are reusable", sigs.every((sig) => chatNodeReusable(sig, sig)));
  check(
    "a changed message node is not reusable",
    !chatNodeReusable(sigs[3], sigs[3] + "-changed")
  );
  check("a missing signature is never reused", !chatNodeReusable("", "anything"));

  // 2. Markdown fidelity: common block/inline content, fully escaped.
  const markdown = markdownLite(
    [
      "# Heading",
      "",
      "A **bold** *italic* ~~gone~~ `inline` [link](https://example.com) <script>alert(1)</script>",
      "",
      "> quoted line",
      "> second line",
      "",
      "- one",
      "- two",
      "",
      "1. first",
      "2. second",
      "",
      "| Name | Value |",
      "| --- | ---: |",
      "| a | 1 |",
      "",
      "```js",
      "const x = 'hi'; // comment",
      "```",
      "",
      "- [ ] todo",
      "- [x] done",
    ].join("\n")
  );
  [
    "<h4>Heading</h4>",
    "<strong>bold</strong>",
    "<em>italic</em>",
    "<del>gone</del>",
    "<code>inline</code>",
    'class="sv-link"',
    "<blockquote>",
    "<ul>",
    "<ol>",
    "<table",
    "<th",
    "<td",
    'data-lang="js"',
    "sv-code-copy",
    "sv-code-lang",
    "tok-keyword",
    "tok-string",
    "tok-comment",
    "task-list-item",
    "data-checklist-index",
    "disabled",
  ].forEach((needle) => includes("markdown fidelity", markdown, needle));
  check("inline script is escaped", markdown.indexOf("<script>") === -1 && markdown.indexOf("&lt;script&gt;") !== -1);
  check(
    "code content is escaped",
    markdownLite("```html\n<img src=x onerror=alert(1)>\n```").indexOf("<img") === -1
  );
  const largeCode = markdownLite("```js\n" + "const value = 1;\n".repeat(400) + "```");
  check("very large code blocks collapse on demand", largeCode.indexOf("sv-code-details") !== -1);
  check("collapsed code keeps its copy affordance", largeCode.indexOf("sv-code-copy") !== -1);

  // 3. Measured scaling: 4x the transcript must stay far below quadratic.
  function timeRender(copies) {
    const chunks = [];
    for (let c = 0; c < copies; c++) for (const m of messages) chunks.push(m.text || "");
    const text = chunks.join("\n\n");
    markdownLite(text); // warm up
    const samples = [];
    for (let i = 0; i < 5; i++) {
      const start = Date.now();
      const out = markdownLite(text);
      check("render produced output", out.length > 0);
      samples.push(Date.now() - start);
    }
    samples.sort((a, b) => a - b);
    return Math.max(1, samples[2]); // median, floored to 1ms
  }
  const one = timeRender(1);
  const four = timeRender(4);
  const ratio = four / one;
  check(
    "markdown rendering scales linearly, not quadratically",
    ratio < 12,
    "4x input took " + ratio.toFixed(2) + "x (1x=" + one + "ms, 4x=" + four + "ms)"
  );

  if (failures.length) {
    reportError("FAILURES:\n" + failures.join("\n"));
    throw new Error(failures.length + " chat purity check(s) failed");
  }
  reportOk("ALL_OK");
})();

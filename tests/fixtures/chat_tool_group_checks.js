// Pure-function checks for the chat tool-group helper (cycle 1 of the
// chat-parity tool-grouping card: DOM-free pure region only).
//
// This file is concatenated by tests/chat_tool_group_pure.rs after a
// `GLOBAL_SECTION` selector, the real v2 transcript fixture
// (tests/fixtures/opencode_v2_chat_transcript.json) and the pure region
// extracted from static/app.js between:
//
//   // chat-pure:toolgroup:start
//   ...pure functions...
//   // chat-pure:toolgroup:end
//
// It runs under gjs (preferred) or node without a DOM, mirroring
// tests/fixtures/chat_pure_checks.js. The region must be self-contained:
// no shims are provided, so any reference to document/window or to helpers
// defined outside the region fails here.
//
// ---------------------------------------------------------------------------
// PINNED CONTRACT (stable names for the GREEN phase)
// ---------------------------------------------------------------------------
//   chatToolCategory(name)            -> "commands" | "reads" | "edits" | "tools"
//   chatToolGroupItems(parts)         -> ordered items:
//                                        {kind:"group", parts:[...]} |
//                                        {kind:"part", part:<original>}
//   chatToolGroupSummary(group)       -> {counts:{commands,reads,edits,tools},
//                                        total, running, errors, completed, text}
//   chatToolGroupSignature(group)     -> stable string (patchChatMessageList)
//
// Classifier rule (tolerant, documented per the card): case-insensitive
// SUBSTRING matching against keyword lists, checked in order
// commands -> reads -> edits; first match wins; no match (or an empty /
// missing / non-string name) -> "tools".
//   commands: bash, shell, exec, command, terminal, cmd
//   reads:    read, glob, grep, list, search, find
//   edits:    edit, write, patch, replace, insert, delete, remove, update
// Examples pinned below: "bash"/"Bash"/"shell_exec" -> commands;
// "read"/"read_file"/"ReadFile"/"read-file"/"glob"/"globber"/"grep"/"list"/
// "search" -> reads; "edit"/"edit_file"/"write"/"write_file"/"patch" ->
// edits; "task"/"webfetch"/unknown/empty/null -> tools. Note "write_file"
// and "edit_file" must be edits, so "file" alone is not a reads keyword.
//
// Grouping rule: walk the parts array in order. A run OPENS at a tool part
// (type "tool", matched case-insensitively with "_" normalized to "-") and
// stays open across step-start/step-finish parts, which are ABSORBED into
// the group in order (they never open a run: while no run is open they are
// emitted as standalone {kind:"part"} items). Every other part (text,
// reasoning, file, subtask, todo, unknown types, strings, null, ...) BREAKS
// the run: the open run is flushed as one {kind:"group"} item and the part
// is emitted as a {kind:"part"} item. A single tool still forms a (trivial)
// group of one, so groups always contain >= 1 tool part. Group parts and
// part items wrap the ORIGINAL part objects (no copies) and the input array
// is never mutated. Non-array input -> [].
//
// Summary rule: only TOOL parts inside group.parts count (absorbed step
// parts are ignored). Status is read from part.state.status, else
// part.status, trimmed + lowercased:
//   running-ish: running, streaming, pending    error: error
//   completed:   completed, done                anything else: no bucket
// text = "+ " + the non-zero category counts in FIXED order
// (commands, reads, edits, tools) joined with ", ", each "N label" with the
// singular label when N == 1 ("1 command", "1 read", "1 edit", "1 tool");
// an empty group -> "". summary/signature accept the group descriptor
// ({kind:"group", parts:[...]}) or a bare parts array; null/garbage ->
// empty summary.
//
// Signature rule: a stable, DOM-free string, O(n) in group size. Identical
// parts in identical order with identical statuses -> identical signature
// (structural, not identity-based). Any added / removed / reordered tool
// part, renamed tool, or changed status -> a different signature. Status
// MUST be incorporated (not just part identity) so a streaming tool that
// later completes changes both the signature and the summary (TOCTOU).
// ---------------------------------------------------------------------------

(function () {
  const reportError = typeof printerr === "function" ? printerr : (s) => console.error(s);
  const reportOk = typeof print === "function" ? print : (s) => console.log(s);
  const SECTION = typeof GLOBAL_SECTION !== "undefined" ? String(GLOBAL_SECTION) : "all";
  const failures = [];

  function check(name, condition, detail) {
    if (!condition) failures.push(name + (detail ? " (" + detail + ")" : ""));
  }
  function eq(name, actual, expected) {
    check(
      name,
      actual === expected,
      "expected " + JSON.stringify(expected) + ", got " + JSON.stringify(actual)
    );
  }
  function section(name) {
    return SECTION === "all" || SECTION === name;
  }

  // ---- shape helpers (mirror tests/fixtures/opencode_v2_chat_transcript.json) ----
  function toolPart(id, name, status) {
    const part = {
      type: "tool",
      id: id,
      sessionID: "ses_tg",
      messageID: "msg_tg",
      tool: name,
      name: name,
      callID: "call_" + id,
      state: { status: status, input: { command: "echo hi" }, time: { start: 1000 } },
    };
    if (status === "completed" || status === "done") {
      part.state.output = "ok";
      part.state.time.end = 2000;
    }
    if (status === "error") part.state.error = "boom";
    return part;
  }
  function textPart(id) {
    return { type: "text", id: id, sessionID: "ses_tg", messageID: "msg_tg", text: "hello" };
  }
  function reasoningPart(id) {
    return { type: "reasoning", id: id, sessionID: "ses_tg", messageID: "msg_tg", text: "thinking" };
  }
  function stepStartPart(id) {
    return { type: "step-start", id: id, sessionID: "ses_tg", messageID: "msg_tg", time: { start: 1000 } };
  }
  function stepFinishPart(id) {
    return { type: "step-finish", id: id, sessionID: "ses_tg", messageID: "msg_tg", reason: "stop", time: { start: 1000, end: 2000 } };
  }
  function filePart(id) {
    return { type: "file", id: id, sessionID: "ses_tg", messageID: "msg_tg", name: "report.txt", mime: "text/plain" };
  }
  function groupsOf(items) {
    return items.filter((it) => it && it.kind === "group");
  }
  function fixtureMessages() {
    return typeof FIXTURE !== "undefined" && FIXTURE && Array.isArray(FIXTURE.data) ? FIXTURE.data : [];
  }

  // -------------------------------------------------------------------------
  if (section("classifier")) {
    // commands
    eq("classifier: bash", chatToolCategory("bash"), "commands");
    eq("classifier: Bash (case-insensitive)", chatToolCategory("Bash"), "commands");
    eq("classifier: BASH (case-insensitive)", chatToolCategory("BASH"), "commands");
    eq("classifier: shell", chatToolCategory("shell"), "commands");
    eq("classifier: shell_exec (separator tolerance)", chatToolCategory("shell_exec"), "commands");
    eq("classifier: exec", chatToolCategory("exec"), "commands");
    // reads
    eq("classifier: read", chatToolCategory("read"), "reads");
    eq("classifier: read_file", chatToolCategory("read_file"), "reads");
    eq("classifier: ReadFile (case-insensitive)", chatToolCategory("ReadFile"), "reads");
    eq("classifier: read-file (hyphen separator)", chatToolCategory("read-file"), "reads");
    eq("classifier: glob", chatToolCategory("glob"), "reads");
    eq("classifier: globber (substring)", chatToolCategory("globber"), "reads");
    eq("classifier: grep", chatToolCategory("grep"), "reads");
    eq("classifier: list", chatToolCategory("list"), "reads");
    eq("classifier: search", chatToolCategory("search"), "reads");
    // edits
    eq("classifier: edit", chatToolCategory("edit"), "edits");
    eq("classifier: edit_file", chatToolCategory("edit_file"), "edits");
    eq("classifier: write", chatToolCategory("write"), "edits");
    eq("classifier: write_file", chatToolCategory("write_file"), "edits");
    eq("classifier: patch", chatToolCategory("patch"), "edits");
    eq("classifier: Patch (case-insensitive)", chatToolCategory("Patch"), "edits");
    // tools / unknown / empty
    eq("classifier: task", chatToolCategory("task"), "tools");
    eq("classifier: webfetch", chatToolCategory("webfetch"), "tools");
    eq("classifier: unknown name", chatToolCategory("frobnicate"), "tools");
    eq("classifier: empty name", chatToolCategory(""), "tools");
    eq("classifier: null name", chatToolCategory(null), "tools");
    eq("classifier: undefined name", chatToolCategory(undefined), "tools");
    eq("classifier: non-string name", chatToolCategory(42), "tools");
  }

  // -------------------------------------------------------------------------
  if (section("grouping")) {
    // consecutive tools form one group, order preserved, original objects
    const tA = toolPart("t1", "bash", "completed");
    const tB = toolPart("t2", "read", "completed");
    const tC = toolPart("t3", "edit", "completed");
    let items = chatToolGroupItems([tA, tB, tC]);
    eq("grouping: three consecutive tools -> one item", items.length, 1);
    eq("grouping: item kind", items[0].kind, "group");
    eq("grouping: group holds all three parts", items[0].parts.length, 3);
    eq("grouping: order preserved (1)", items[0].parts[0].id, "t1");
    eq("grouping: order preserved (2)", items[0].parts[1].id, "t2");
    eq("grouping: order preserved (3)", items[0].parts[2].id, "t3");
    check(
      "grouping: group parts are the original objects",
      items[0].parts[0] === tA && items[0].parts[1] === tB && items[0].parts[2] === tC
    );

    // a single tool still forms a (trivial) group of one (pinned behavior)
    items = chatToolGroupItems([toolPart("t1", "bash", "completed")]);
    eq("grouping: single tool -> one item", items.length, 1);
    eq("grouping: single tool -> item kind", items[0].kind, "group");
    eq("grouping: single tool -> group of one", items[0].parts.length, 1);

    // text breaks the run
    const tX = textPart("x1");
    items = chatToolGroupItems([toolPart("t1", "bash", "completed"), toolPart("t2", "bash", "completed"), tX, toolPart("t3", "read", "completed")]);
    eq("grouping: text breaks -> three items", items.length, 3);
    eq("grouping: text breaks -> item 0 kind", items[0].kind, "group");
    eq("grouping: text breaks -> item 0 group size", items[0].parts.length, 2);
    eq("grouping: text breaks -> item 1 kind", items[1].kind, "part");
    eq("grouping: text breaks -> item 1 is the text part", items[1].part && items[1].part.type, "text");
    check("grouping: part item wraps the original object", items[1].part === tX);
    eq("grouping: text breaks -> item 2 kind", items[2].kind, "group");
    eq("grouping: text breaks -> item 2 group size", items[2].parts.length, 1);

    // reasoning breaks the run
    items = chatToolGroupItems([toolPart("t1", "bash", "completed"), reasoningPart("r1"), toolPart("t2", "bash", "completed")]);
    eq("grouping: reasoning breaks -> three items", items.length, 3);
    eq("grouping: reasoning breaks -> item 1 kind", items[1].kind, "part");
    eq("grouping: reasoning breaks -> item 1 type", items[1].part && items[1].part.type, "reasoning");
    eq("grouping: reasoning breaks -> two groups", groupsOf(items).length, 2);

    // step boundaries do NOT break the run; step parts are absorbed in order
    items = chatToolGroupItems([
      toolPart("t1", "bash", "completed"),
      stepFinishPart("sf1"),
      stepStartPart("ss1"),
      toolPart("t2", "read", "completed"),
    ]);
    eq("grouping: step boundary -> one item", items.length, 1);
    eq("grouping: step boundary -> item kind", items[0].kind, "group");
    eq("grouping: step boundary -> group absorbs steps", items[0].parts.length, 4);
    eq("grouping: step boundary -> order (tool)", items[0].parts[0].id, "t1");
    eq("grouping: step boundary -> order (step-finish)", items[0].parts[1].type, "step-finish");
    eq("grouping: step boundary -> order (step-start)", items[0].parts[2].type, "step-start");
    eq("grouping: step boundary -> order (tool)", items[0].parts[3].id, "t2");

    // multiple step boundaries still form one group
    items = chatToolGroupItems([
      toolPart("t1", "bash", "completed"),
      stepFinishPart("sf1"),
      stepStartPart("ss1"),
      toolPart("t2", "read", "completed"),
      stepFinishPart("sf2"),
      stepStartPart("ss2"),
      toolPart("t3", "edit", "completed"),
    ]);
    eq("grouping: multiple step boundaries -> one item", items.length, 1);
    eq("grouping: multiple step boundaries -> kind", items[0].kind, "group");
    eq("grouping: multiple step boundaries -> seven parts", items[0].parts.length, 7);

    // a leading step part (no open run) is emitted standalone
    items = chatToolGroupItems([stepStartPart("ss1"), toolPart("t1", "bash", "completed"), toolPart("t2", "bash", "completed")]);
    eq("grouping: leading step -> two items", items.length, 2);
    eq("grouping: leading step -> item 0 kind", items[0].kind, "part");
    eq("grouping: leading step -> item 0 type", items[0].part && items[0].part.type, "step-start");
    eq("grouping: leading step -> item 1 kind", items[1].kind, "group");
    eq("grouping: leading step -> item 1 group size", items[1].parts.length, 2);

    // a trailing step part inside an open run is absorbed
    items = chatToolGroupItems([toolPart("t1", "bash", "completed"), stepFinishPart("sf1"), textPart("x1")]);
    eq("grouping: trailing step -> two items", items.length, 2);
    eq("grouping: trailing step -> item 0 kind", items[0].kind, "group");
    eq("grouping: trailing step -> group absorbs the step-finish", items[0].parts.length, 2);
    eq("grouping: trailing step -> item 1 kind", items[1].kind, "part");
    eq("grouping: trailing step -> item 1 type", items[1].part && items[1].part.type, "text");

    // every other part type breaks the run
    items = chatToolGroupItems([toolPart("t1", "bash", "completed"), filePart("f1"), toolPart("t2", "bash", "completed")]);
    eq("grouping: file breaks -> three items", items.length, 3);
    eq("grouping: file breaks -> item 1 kind", items[1].kind, "part");
    eq("grouping: file breaks -> item 1 type", items[1].part && items[1].part.type, "file");
    eq("grouping: file breaks -> two groups", groupsOf(items).length, 2);

    // step-only sequences produce no groups
    items = chatToolGroupItems([stepStartPart("ss1"), stepFinishPart("sf1")]);
    eq("grouping: step-only -> no groups", groupsOf(items).length, 0);
    eq("grouping: step-only -> two standalone parts", items.length, 2);

    // no-tool messages produce no groups
    items = chatToolGroupItems([textPart("x1"), reasoningPart("r1")]);
    eq("grouping: text+reasoning -> no groups", groupsOf(items).length, 0);
    eq("grouping: text+reasoning -> two standalone parts", items.length, 2);

    // empty / invalid input
    eq("grouping: empty array -> no items", chatToolGroupItems([]).length, 0);
    eq("grouping: null -> no items", chatToolGroupItems(null).length, 0);
    eq("grouping: undefined -> no items", chatToolGroupItems(undefined).length, 0);
    eq("grouping: non-array -> no items", chatToolGroupItems("nope").length, 0);

    // part type matching is case-insensitive and normalizes underscores
    items = chatToolGroupItems([
      { type: "Tool", id: "t1", name: "bash", state: { status: "completed" } },
      { type: "STEP_START", id: "ss1" },
      toolPart("t2", "read", "completed"),
    ]);
    eq("grouping: case/underscore tolerance -> one item", items.length, 1);
    eq("grouping: case/underscore tolerance -> kind", items[0].kind, "group");
    eq("grouping: case/underscore tolerance -> three parts", items[0].parts.length, 3);

    // the input array is never mutated
    const inputParts = [toolPart("t1", "bash", "completed"), textPart("x1")];
    const snapshot = JSON.stringify(inputParts);
    chatToolGroupItems(inputParts);
    eq("grouping: input array is not mutated", JSON.stringify(inputParts), snapshot);

    // mixed sequence produces the right ordered item sequence
    items = chatToolGroupItems([
      stepStartPart("ss0"),
      toolPart("t1", "bash", "completed"),
      toolPart("t2", "read", "completed"),
      stepFinishPart("sf1"),
      stepStartPart("ss1"),
      toolPart("t3", "edit", "completed"),
      textPart("x1"),
      toolPart("t4", "task", "completed"),
      reasoningPart("r1"),
      toolPart("t5", "bash", "completed"),
    ]);
    eq("grouping: mixed -> six items", items.length, 6);
    eq("grouping: mixed -> item 0 kind", items[0].kind, "part");
    eq("grouping: mixed -> item 0 id", items[0].part && items[0].part.id, "ss0");
    eq("grouping: mixed -> item 1 kind", items[1].kind, "group");
    eq("grouping: mixed -> item 1 group size", items[1].parts.length, 5);
    eq("grouping: mixed -> item 2 kind", items[2].kind, "part");
    eq("grouping: mixed -> item 2 id", items[2].part && items[2].part.id, "x1");
    eq("grouping: mixed -> item 3 kind", items[3].kind, "group");
    eq("grouping: mixed -> item 3 group size", items[3].parts.length, 1);
    eq("grouping: mixed -> item 4 kind", items[4].kind, "part");
    eq("grouping: mixed -> item 4 id", items[4].part && items[4].part.id, "r1");
    eq("grouping: mixed -> item 5 kind", items[5].kind, "group");
    eq("grouping: mixed -> item 5 group size", items[5].parts.length, 1);

    // real v2 fixture shapes (tests/fixtures/opencode_v2_chat_transcript.json)
    const msgs = fixtureMessages();
    const msgFinal = msgs.find((m) => m && m.id === "msg_a_final");
    check("grouping: fixture msg_a_final present", !!msgFinal);
    if (msgFinal) {
      // content: [step-start, reasoning, text, tool(bash,completed), file, step-finish]
      items = chatToolGroupItems(msgFinal.content);
      eq("grouping: fixture msg_a_final -> six items", items.length, 6);
      eq("grouping: fixture msg_a_final -> exactly one group", groupsOf(items).length, 1);
      eq("grouping: fixture msg_a_final -> group at index 3", items[3].kind, "group");
      const g = groupsOf(items)[0];
      eq("grouping: fixture msg_a_final -> group size", g.parts.length, 1);
      eq("grouping: fixture msg_a_final -> group holds the bash tool", g.parts[0].id, "tool_bash_1");
      eq("grouping: fixture msg_a_final -> item 5 kind", items[5].kind, "part");
      eq("grouping: fixture msg_a_final -> trailing step-finish standalone", items[5].part && items[5].part.type, "step-finish");
    }
    const msgTools = msgs.find((m) => m && m.id === "msg_a_tools");
    check("grouping: fixture msg_a_tools present", !!msgTools);
    if (msgTools) {
      // content: [subtask, todo, tool(edit,error)]
      items = chatToolGroupItems(msgTools.content);
      eq("grouping: fixture msg_a_tools -> three items", items.length, 3);
      eq("grouping: fixture msg_a_tools -> exactly one group", groupsOf(items).length, 1);
      const g = groupsOf(items)[0];
      eq("grouping: fixture msg_a_tools -> group size", g.parts.length, 1);
      eq("grouping: fixture msg_a_tools -> group holds the edit tool", g.parts[0].id, "tool_edit_error");
    }
  }

  // -------------------------------------------------------------------------
  if (section("summary")) {
    function summaryOf(parts) {
      return chatToolGroupSummary({ kind: "group", parts: parts });
    }

    let s = summaryOf([
      toolPart("t1", "bash", "completed"),
      toolPart("t2", "bash", "completed"),
      toolPart("t3", "read", "completed"),
    ]);
    eq("summary: counts commands", s.counts.commands, 2);
    eq("summary: counts reads", s.counts.reads, 1);
    eq("summary: counts edits", s.counts.edits, 0);
    eq("summary: counts tools", s.counts.tools, 0);
    eq("summary: total", s.total, 3);
    eq("summary: running", s.running, 0);
    eq("summary: errors", s.errors, 0);
    eq("summary: completed", s.completed, 3);
    eq("summary: text", s.text, "+ 2 commands, 1 read");

    // singular / plural labels
    eq("summary: text singular command", summaryOf([toolPart("t1", "bash", "completed")]).text, "+ 1 command");
    eq("summary: text plural commands", summaryOf([toolPart("t1", "bash", "completed"), toolPart("t2", "shell", "completed")]).text, "+ 2 commands");
    eq("summary: text singular read", summaryOf([toolPart("t1", "read", "completed")]).text, "+ 1 read");
    eq("summary: text plural reads", summaryOf([toolPart("t1", "read", "completed"), toolPart("t2", "glob", "completed")]).text, "+ 2 reads");
    eq("summary: text singular edit", summaryOf([toolPart("t1", "edit", "completed")]).text, "+ 1 edit");
    eq("summary: text plural edits", summaryOf([toolPart("t1", "edit", "completed"), toolPart("t2", "write", "completed")]).text, "+ 2 edits");
    eq("summary: text singular tool", summaryOf([toolPart("t1", "task", "completed")]).text, "+ 1 tool");
    eq("summary: text plural tools", summaryOf([toolPart("t1", "task", "completed"), toolPart("t2", "webfetch", "completed")]).text, "+ 2 tools");

    // fixed category order in text regardless of part order
    s = summaryOf([
      toolPart("t1", "task", "completed"),
      toolPart("t2", "edit", "completed"),
      toolPart("t3", "read", "completed"),
      toolPart("t4", "bash", "completed"),
    ]);
    eq("summary: text fixed category order", s.text, "+ 1 command, 1 read, 1 edit, 1 tool");

    // status buckets: running/streaming/pending -> running; error -> errors;
    // completed/done -> completed
    s = summaryOf([
      toolPart("t1", "bash", "running"),
      toolPart("t2", "read", "streaming"),
      toolPart("t3", "edit", "pending"),
      toolPart("t4", "task", "error"),
      toolPart("t5", "bash", "completed"),
      toolPart("t6", "read", "done"),
    ]);
    eq("summary: running counts running+streaming+pending", s.running, 3);
    eq("summary: errors counts error", s.errors, 1);
    eq("summary: completed counts completed+done", s.completed, 2);
    eq("summary: status buckets total", s.total, 6);
    eq("summary: status buckets commands", s.counts.commands, 2);
    eq("summary: status buckets reads", s.counts.reads, 2);
    eq("summary: status buckets edits", s.counts.edits, 1);
    eq("summary: status buckets tools", s.counts.tools, 1);
    eq("summary: status buckets text", s.text, "+ 2 commands, 2 reads, 1 edit, 1 tool");

    // status read from part.status when state.status is missing
    s = summaryOf([{ type: "tool", id: "t1", name: "bash", status: "running" }]);
    eq("summary: status fallback part.status -> running", s.running, 1);

    // status matching is case-insensitive
    s = summaryOf([toolPart("t1", "bash", "RUNNING"), toolPart("t2", "read", "Error")]);
    eq("summary: status case-insensitive running", s.running, 1);
    eq("summary: status case-insensitive error", s.errors, 1);

    // unknown / missing status: counted in its category, in no status bucket
    s = summaryOf([toolPart("t1", "bash", "paused"), { type: "tool", id: "t2", name: "read" }]);
    eq("summary: unknown status total", s.total, 2);
    eq("summary: unknown status running", s.running, 0);
    eq("summary: unknown status errors", s.errors, 0);
    eq("summary: unknown status completed", s.completed, 0);
    eq("summary: unknown status text", s.text, "+ 1 command, 1 read");

    // non-tool parts inside the group (absorbed steps) are not counted
    s = summaryOf([toolPart("t1", "bash", "completed"), stepFinishPart("sf1"), stepStartPart("ss1")]);
    eq("summary: absorbed steps not counted -> total", s.total, 1);
    eq("summary: absorbed steps not counted -> text", s.text, "+ 1 command");

    // empty group / invalid input
    s = summaryOf([]);
    eq("summary: empty group total", s.total, 0);
    eq("summary: empty group text", s.text, "");
    s = chatToolGroupSummary(null);
    eq("summary: null group total", s.total, 0);
    eq("summary: null group text", s.text, "");

    // a bare parts array is accepted too
    s = chatToolGroupSummary([toolPart("t1", "bash", "completed")]);
    eq("summary: bare array total", s.total, 1);
    eq("summary: bare array text", s.text, "+ 1 command");

    // real v2 fixture shapes
    const msgs = fixtureMessages();
    const msgFinal = msgs.find((m) => m && m.id === "msg_a_final");
    if (msgFinal) {
      const g = groupsOf(chatToolGroupItems(msgFinal.content))[0];
      const fs = chatToolGroupSummary(g);
      eq("summary: fixture msg_a_final text", fs.text, "+ 1 command");
      eq("summary: fixture msg_a_final completed", fs.completed, 1);
      eq("summary: fixture msg_a_final running", fs.running, 0);
    }
    const msgTools = msgs.find((m) => m && m.id === "msg_a_tools");
    if (msgTools) {
      const g = groupsOf(chatToolGroupItems(msgTools.content))[0];
      const fs = chatToolGroupSummary(g);
      eq("summary: fixture msg_a_tools text", fs.text, "+ 1 edit");
      eq("summary: fixture msg_a_tools errors", fs.errors, 1);
    }
  }

  // -------------------------------------------------------------------------
  if (section("signature")) {
    function sigOf(parts) {
      return chatToolGroupSignature({ kind: "group", parts: parts });
    }

    // deterministic + structural (not identity-based)
    const a = toolPart("t1", "bash", "completed");
    const b = toolPart("t2", "read", "completed");
    const s1 = sigOf([a, b]);
    eq("signature: is a non-empty string", typeof s1 === "string" && s1.length > 0, true);
    eq("signature: deterministic (same input twice)", sigOf([a, b]), s1);
    eq(
      "signature: structural (deep-equal rebuild)",
      sigOf([JSON.parse(JSON.stringify(a)), JSON.parse(JSON.stringify(b))]),
      s1
    );

    // status change -> different signature
    const running = toolPart("t1", "bash", "running");
    const completed = toolPart("t1", "bash", "completed");
    check("signature: changes on status change", sigOf([running]) !== sigOf([completed]));

    // addition / removal
    check("signature: changes on part addition", sigOf([a]) !== sigOf([a, b]));
    check("signature: changes on part removal", sigOf([a, b]) !== sigOf([a]));

    // reorder
    check("signature: changes on reorder", sigOf([a, b]) !== sigOf([b, a]));

    // identity (tool name) change
    const renamed = toolPart("t1", "read", "completed");
    check("signature: changes on tool rename", sigOf([a]) !== sigOf([renamed]));

    // empty group still yields a string, distinct from a non-empty group
    const sEmpty = sigOf([]);
    eq("signature: empty group is a string", typeof sEmpty, "string");
    check("signature: empty group differs from non-empty", sEmpty !== s1);

    // a bare parts array is accepted and agrees with the descriptor form
    eq("signature: bare array agrees with descriptor", chatToolGroupSignature([a, b]), s1);

    // streaming TOCTOU: the last tool is still streaming, then completes;
    // both the signature and the summary must change (status incorporated).
    const streamRun = [toolPart("t1", "bash", "completed"), toolPart("t2", "read", "streaming")];
    const donePart = toolPart("t2", "read", "completed");
    donePart.state.output = "file contents";
    const streamDone = [toolPart("t1", "bash", "completed"), donePart];
    check(
      "signature TOCTOU: changes when the streaming tool completes",
      sigOf(streamRun) !== sigOf(streamDone)
    );
    const sumBefore = chatToolGroupSummary({ kind: "group", parts: streamRun });
    const sumAfter = chatToolGroupSummary({ kind: "group", parts: streamDone });
    eq("summary TOCTOU: running before", sumBefore.running, 1);
    eq("summary TOCTOU: running after", sumAfter.running, 0);
    eq("summary TOCTOU: completed before", sumBefore.completed, 1);
    eq("summary TOCTOU: completed after", sumAfter.completed, 2);
    check(
      "summary TOCTOU: summary object changes",
      JSON.stringify(sumBefore) !== JSON.stringify(sumAfter)
    );

    // pending -> error also changes signature + summary
    check(
      "signature TOCTOU: pending->error changes signature",
      sigOf([toolPart("t1", "edit", "pending")]) !== sigOf([toolPart("t1", "edit", "error")])
    );
    eq(
      "summary TOCTOU: pending->error errors after",
      chatToolGroupSummary({ kind: "group", parts: [toolPart("t1", "edit", "error")] }).errors,
      1
    );

    // cheap: O(n) in group size (generous absolute bound, gjs or node)
    const big = [];
    for (let i = 0; i < 2000; i++) {
      big.push(toolPart("t" + i, i % 2 ? "bash" : "read", "completed"));
    }
    const bigGroup = { kind: "group", parts: big };
    const start = Date.now();
    let acc = "";
    for (let i = 0; i < 10; i++) acc = chatToolGroupSignature(bigGroup);
    const elapsed = Date.now() - start;
    check("signature: cheap for large groups (10x2000 parts in " + elapsed + "ms)", elapsed < 5000);
    eq("signature: large group signature is stable", chatToolGroupSignature(bigGroup), acc);
  }

  // -------------------------------------------------------------------------
  if (failures.length) {
    reportError("FAILURES:\n" + failures.join("\n"));
    throw new Error(failures.length + " tool-group purity check(s) failed");
  }
  reportOk("ALL_OK");
})();

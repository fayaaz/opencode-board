// Executable DOM-harness checks for cycle 2 of the chat-parity tool-grouping
// card (renderer + CSS integration). Concatenated by
// tests/chat_tool_group_dom.rs after GLOBAL_SECTION, FIXTURE,
// tests/fixtures/chat_tool_group_dom_stub.js and the real static/app.js
// (with boot/wiring calls stripped). Runs under gjs (preferred) or node.
//
// PINNED CONTRACT (stable names for the GREEN implementer):
// - sessionToolGroupHtml(group, context) renders a collapsed
//   <details class="sv-tool-group" data-group-sig="chatToolGroupSignature(group)">
//     <summary class="sv-tool-group-header" role="button" aria-label="...">
//       chatToolGroupSummary(group).text (TUI counts, e.g. "+ 2 commands, 1 read")
//       + <span class="sv-tool-group-running"> when summary.running > 0
//       + <span class="sv-tool-group-error"> when summary.errors > 0
//     </summary>
//     <div class="sv-tool-group-body"> ... every part inside group.parts via the
//       existing per-part renderers (sessionToolHtml for tools,
//       sessionStepStartHtml/sessionStepFinishHtml for absorbed step parts) ...
//     </div>
//   </details>
//   Explicit a11y contract: role="button" on the group <summary> plus an
//   aria-label whose accessible name includes the group summary text.
// - sessionMessageElement's assistant branch uses chatToolGroupItems(...) on
//   the content-parts list and sessionToolGroupHtml(...) on group items, so
//   consecutive tools across step boundaries collapse into ONE group while
//   text / reasoning / file / subtask / todo parts break runs.
// - sessionMessageSignature incorporates chatToolGroupSignature so streaming
//   status changes (TOCTOU) update the group summary live through the patcher,
//   preserving nested <details> open state and not forcing scroll when not near
//   the bottom.
// - Copy buttons (bindChatCopyButton/rebindChatCopy) and child-session
//   navigation hooks (data-child-session-id) stay intact inside groups.

(async function () {
  var H = globalThis.__harness;
  var SECTION = typeof GLOBAL_SECTION !== "undefined" ? String(GLOBAL_SECTION) : "all";
  var failures = [];

  function check(name, cond, detail) {
    if (!cond) failures.push(name + (detail ? " (" + detail + ")" : ""));
  }
  function safeJson(v) { try { return JSON.stringify(v); } catch (e) { return String(v); } }
  function eq(name, actual, expected) {
    var same = (actual && typeof actual === "object") || (expected && typeof expected === "object")
      ? safeJson(actual) === safeJson(expected)
      : actual === expected;
    if (!same) check(name, false, "expected " + safeJson(expected) + ", got " + safeJson(actual));
  }
  function section(name) { return SECTION === "all" || SECTION === name; }
  function show(label, value) {
    var out = typeof value === "string" ? value : JSON.stringify(value);
    H.print("===SECTION:" + label + "===\n" + out + "\n===END:" + label + "===");
  }
  function fail(label, err) {
    show(label, "__ERROR__ " + ((err && err.message) || String(err)));
  }
  async function run(label, fn) {
    if (!section(label)) return;
    try {
      var value = await fn();
      show(label, value || "OK");
    } catch (e) {
      fail(label, e);
    }
  }

  function requireRenderer() {
    if (typeof sessionToolGroupHtml !== "function") {
      throw new Error("MISSING_BEHAVIOUR: sessionToolGroupHtml is not defined in static/app.js (cycle 2 group renderer not implemented yet)");
    }
    if (String(sessionMessageElement).indexOf("chatToolGroupItems(") === -1) {
      throw new Error("MISSING_BEHAVIOUR: sessionMessageElement does not call chatToolGroupItems on its content parts (tools are still rendered one by one)");
    }
    if (String(sessionMessageElement).indexOf("sessionToolGroupHtml(") === -1) {
      throw new Error("MISSING_BEHAVIOUR: sessionMessageElement does not render group items with sessionToolGroupHtml");
    }
  }
  function assert(cond, msg) { if (!cond) throw new Error("ASSERTION FAILED: " + msg); }

  function fixtureMessages() {
    return FIXTURE && Array.isArray(FIXTURE.data) ? FIXTURE.data : [];
  }
  function fixtureMessage(id) { return fixtureMessages().find(function (m) { return m && m.id === id; }); }
  function toolPart(id, name, status, extra) {
    var state = Object.assign({ status: status, input: { command: "echo " + id }, time: { start: 1000 } }, extra || {});
    if (status === "completed" || status === "done") {
      state.output = state.output !== undefined ? state.output : "ok " + id;
      state.time.end = 2000;
    }
    if (status === "error") state.error = state.error || "boom " + id;
    return {
      type: "tool", id: id, sessionID: "ses_owner", messageID: "msg_dom", tool: name, name: name,
      callID: "call_" + id, state: state,
    };
  }
  function textPart(id, text) {
    return { type: "text", id: id, sessionID: "ses_owner", messageID: "msg_dom", text: text };
  }
  function reasoningPart(id, text) {
    return { type: "reasoning", id: id, sessionID: "ses_owner", messageID: "msg_dom", text: text };
  }
  function stepPart(type, id) {
    return { type: type, id: id, sessionID: "ses_owner", messageID: "msg_dom", time: { start: 1000, end: 2000 } };
  }
  function assistantMsg(id, content) {
    return { id: id, type: "assistant", role: "assistant", sessionID: "ses_owner", time: { created: 1700000000000 }, content: content };
  }
  function groupEl(group) {
    var html = sessionToolGroupHtml(group, { agent: "build", modelRef: "test", sessionId: "ses_owner" });
    assert(typeof html === "string" && html.length > 0, "sessionToolGroupHtml should return an HTML string");
    var holder = document.createElement("div");
    holder.innerHTML = html;
    return holder.firstElementChild;
  }

  // -------------------------------------------------------------------------
  await run("summary_and_indicators", function () {
    requireRenderer();
    var g1 = {
      kind: "group",
      parts: [
        toolPart("t1", "bash", "completed"),
        toolPart("t2", "shell", "completed"),
        toolPart("t3", "read", "completed"),
      ],
    };
    var el1 = groupEl(g1);
    assert(!!el1, "group renderer should return a root element");
    eq("group root is a details", el1.tagName, "DETAILS");
    assert(el1.classList.contains("sv-tool-group"), "group root should carry class sv-tool-group");
    eq("group default collapsed", el1.open, false);
    eq("data-group-sig exposes group signature", el1.getAttribute("data-group-sig"), chatToolGroupSignature(g1));

    var summary1 = el1.querySelector("summary.sv-tool-group-header");
    assert(!!summary1, "group should have <summary class=\"sv-tool-group-header\">");
    eq("a11y contract: summary role=button", summary1.getAttribute("role"), "button");
    var aria1 = summary1.getAttribute("aria-label") || "";
    assert(aria1.indexOf("+ 2 commands, 1 read") !== -1, "summary aria-label should name the TUI counts, got " + JSON.stringify(aria1));
    assert(summary1.textContent.indexOf("+ 2 commands, 1 read") !== -1, "summary text should show TUI text '+ 2 commands, 1 read', got " + JSON.stringify(summary1.textContent));
    eq("no running indicator when running=0", summary1.querySelector(".sv-tool-group-running"), null);
    eq("no error indicator when errors=0", summary1.querySelector(".sv-tool-group-error"), null);
    var body1 = el1.querySelector(".sv-tool-group-body");
    assert(!!body1, "group should have a .sv-tool-group-body");
    eq("group body renders every part via sessionToolHtml", body1.querySelectorAll(".sv-tool").length, 3);

    // Mixed statuses: running/streaming/pending + error + completed/done
    var g2 = {
      kind: "group",
      parts: [
        toolPart("r1", "bash", "running"),
        toolPart("r2", "read", "streaming"),
        toolPart("r3", "edit", "pending"),
        toolPart("e1", "task", "error"),
        toolPart("c1", "bash", "completed"),
        toolPart("c2", "read", "done"),
      ],
    };
    var sum2 = chatToolGroupSummary(g2);
    var el2 = groupEl(g2);
    var summary2 = el2.querySelector("summary.sv-tool-group-header");
    assert(summary2.textContent.indexOf(sum2.text) !== -1, "group summary should show " + JSON.stringify(sum2.text) + ", got " + JSON.stringify(summary2.textContent));
    var running = summary2.querySelector(".sv-tool-group-running");
    assert(!!running, "summary should include a .sv-tool-group-running indicator when running > 0");
    assert(/\b3\b/.test(running.textContent) || /running/i.test(running.textContent), "running indicator should convey the count (3) or 'running', got " + JSON.stringify(running.textContent));
    var err = summary2.querySelector(".sv-tool-group-error");
    assert(!!err, "summary should include a .sv-tool-group-error indicator when errors > 0");
    assert(/\b1\b/.test(err.textContent) || /error/i.test(err.textContent), "error indicator should convey the count (1) or 'error', got " + JSON.stringify(err.textContent));
    eq("group body renders all six tool disclosures", el2.querySelectorAll(".sv-tool").length, 6);
    return "OK: summary text, role/aria-label, running/error indicators and per-part bodies";
  });

  // -------------------------------------------------------------------------
  await run("rich_bodies", async function () {
    requireRenderer();
    var diffPart = toolPart("d1", "edit", "completed", {
      output: "edited",
      metadata: { files: [{ path: "src/lib.rs", patch: "@@ -1 +1 @@\n-old\n+new" }] },
    });
    var outputPart = toolPart("o1", "bash", "completed", { output: "test result: ok. 12 passed" });
    var todoPart = toolPart("td1", "todowrite", "completed", {
      input: { todos: [{ content: "Do the thing", status: "completed" }] },
    });
    var childPart = toolPart("ch1", "task", "completed", {
      metadata: { sessionId: "ses_child_42" },
    });
    var errorPart = toolPart("er1", "edit", "error", { error: "permission denied", input: { path: "src/lib.rs" } });
    var group = { kind: "group", parts: [diffPart, outputPart, todoPart, childPart, errorPart] };
    var el = groupEl(group);
    eq("every tool part rendered in group body", el.querySelectorAll(".sv-tool").length, 5);
    assert(el.querySelectorAll(".sv-diff-file").length >= 1, "diff body should render .sv-diff-file");
    var addNodes = el.querySelectorAll(".sv-diff-add");
    assert(addNodes.length >= 1 && addNodes.some(function (n) { return n.textContent.indexOf("+new") !== -1; }),
      "diff body should render added lines (.sv-diff-add)");
    var inputs = el.querySelectorAll(".sv-tool-input");
    assert(inputs.length > 0 && inputs.some(function (n) { return n.textContent.indexOf("src/lib.rs") !== -1; }),
      "input body should remain intact (.sv-tool-input)");
    assert(el.querySelector(".sv-tool-output") && el.querySelector(".sv-tool-output").textContent.indexOf("12 passed") !== -1,
      "output body should remain intact (.sv-tool-output)");
    assert(el.querySelector(".sv-todo") && el.querySelector(".sv-todo").textContent.indexOf("Do the thing") !== -1,
      "todo body should remain intact (.sv-todo)");
    var child = el.querySelector('.sv-child-session-link[data-child-session-id="ses_child_42"]');
    assert(!!child, "child-session navigation hook should stay intact inside the group (.sv-child-session-link[data-child-session-id])");
    var errText = el.querySelector(".sv-tool-error-text");
    assert(!!errText && errText.textContent.indexOf("permission denied") !== -1,
      "error body should remain intact (.sv-tool-error-text)");
    // Tool icon glyphs (OPENCO-178) still present on inner tool headers.
    var icons = el.querySelectorAll(".sv-tool-icon").map(function (n) { return n.textContent; });
    assert(icons.indexOf("✓") !== -1 && icons.indexOf("✗") !== -1, "inner tool headers should keep status glyphs, got " + JSON.stringify(icons));

    // Message-level copy button still bound on an assistant message with groups.
    var msg = assistantMsg("msg_rich", [textPart("tx_rich", "Here are the results.")].concat(group.parts));
    var msgEl = sessionMessageElement(msg, null);
    var copyBtn = msgEl.querySelector(".chat-copy-btn");
    assert(!!copyBtn, "assistant message with groups should still have a .chat-copy-btn");
    eq("copy button is bound", copyBtn.chatCopyBound, true);
    assert(copyBtn.getAttribute("aria-label") === "Copy message", "copy button aria-label should stay intact");
    H.clipboardWrites.length = 0;
    copyBtn.click();
    await Promise.resolve();
    await Promise.resolve();
    assert(H.clipboardWrites.length === 1, "clicking copy button should invoke copyChatText (clipboard write count " + H.clipboardWrites.length + ")");
    rebindChatCopy(msgEl);
    copyBtn.click();
    await Promise.resolve();
    await Promise.resolve();
    assert(H.clipboardWrites.length === 2, "rebindChatCopy should keep the copy button bound exactly once after rebind");
    return "OK: diff, input, output, todo, child-session link, error, tool glyphs and copy button";
  });

  // -------------------------------------------------------------------------
  await run("streaming_toctou", function () {
    requireRenderer();
    // Real v2 fixture shape (tests/fixtures/opencode_v2_chat_transcript.json)
    var fixture = fixtureMessage("msg_a_final");
    assert(!!fixture && Array.isArray(fixture.content), "fixture msg_a_final should exist");
    var fixtureBash = fixture.content.find(function (p) { return p && p.id === "tool_bash_1"; });
    assert(!!fixtureBash, "fixture msg_a_final should contain tool_bash_1");
    var streaming = JSON.parse(JSON.stringify(fixtureBash));
    streaming.state.status = "streaming";
    delete streaming.state.output;
    delete streaming.state.time.end;
    var completed = JSON.parse(JSON.stringify(fixtureBash));

    var beforeItems = chatToolGroupItems([streaming]);
    var afterItems = chatToolGroupItems([completed]);
    eq("streaming forms one group", beforeItems.length, 1);
    eq("streaming item is a group", beforeItems[0].kind, "group");
    var sigBefore = chatToolGroupSignature(beforeItems[0]);
    var sigAfter = chatToolGroupSignature(afterItems[0]);
    assert(sigBefore !== sigAfter, "group signature must change when a streaming tool completes (TOCTOU)");

    var elBefore = groupEl(beforeItems[0]);
    var elAfter = groupEl(afterItems[0]);
    eq("data-group-sig before", elBefore.getAttribute("data-group-sig"), sigBefore);
    eq("data-group-sig after", elAfter.getAttribute("data-group-sig"), sigAfter);
    assert(!!elBefore.querySelector("summary.sv-tool-group-header .sv-tool-group-running"), "running indicator should show while tool streams");
    eq("running indicator clears on completion", elAfter.querySelector("summary.sv-tool-group-header .sv-tool-group-running"), null);
    assert(elBefore.querySelector(".sv-tool-group-body .sv-diff-file"), "streaming group should keep the fixture's diff metadata body");

    var msgBefore = assistantMsg("msg_stream_before", [streaming]);
    var msgAfter = assistantMsg("msg_stream_after", [completed]);
    assert(sessionMessageSignature(msgBefore) !== sessionMessageSignature(msgAfter),
      "sessionMessageSignature should change across streaming->completed so patchChatMessageList updates live");
    var elMsgBefore = sessionMessageElement(msgBefore, null);
    var elMsgAfter = sessionMessageElement(msgAfter, null);
    eq("assistant message emits one group", elMsgBefore.querySelectorAll(".sv-tool-group").length, 1);
    eq("assistant message group sig before", elMsgBefore.querySelector(".sv-tool-group").getAttribute("data-group-sig"), sigBefore);
    eq("assistant message group sig after", elMsgAfter.querySelector(".sv-tool-group").getAttribute("data-group-sig"), sigAfter);
    assert(!!elMsgBefore.querySelector(".sv-tool-group-running"), "message group summary should show running before completion");
    eq("message group running indicator clears", elMsgAfter.querySelector(".sv-tool-group-running"), null);

    // pending -> error also changes signature + error indicator
    var pending = toolPart("p1", "edit", "pending");
    var failed = toolPart("p1", "edit", "error");
    assert(chatToolGroupSignature({ kind: "group", parts: [pending] }) !== chatToolGroupSignature({ kind: "group", parts: [failed] }),
      "pending->error should change group signature");
    assert(!!groupEl({ kind: "group", parts: [failed] }).querySelector(".sv-tool-group-error"),
      "error indicator should appear when a tool fails during streaming");
    return "OK: streaming status change updates group signature + summary (TOCTOU)";
  });

  // -------------------------------------------------------------------------
  await run("grouping_across_steps", function () {
    requireRenderer();
    var content = [
      stepPart("step-start", "ss0"),
      toolPart("t1", "bash", "completed"),
      stepPart("step-finish", "sf1"),
      stepPart("step-start", "ss1"),
      toolPart("t2", "read", "completed"),
      textPart("tx1", "done"),
      reasoningPart("r1", "thinking"),
      toolPart("t3", "edit", "completed"),
      textPart("tx2", "between"),
      toolPart("t4", "task", "completed"),
    ];
    var el = sessionMessageElement(assistantMsg("msg_group_steps", content), null);
    var groups = el.querySelectorAll(".sv-tool-group");
    eq("consecutive tools + step boundaries collapse into three groups", groups.length, 3);
    eq("first group spans step boundary with two tools", groups[0].querySelectorAll(".sv-tool").length, 2);
    assert(groups[0].querySelector(".sv-step-start") && groups[0].querySelector(".sv-step-finish"),
      "step parts absorbed into the group should still render via sessionStepStartHtml/sessionStepFinishHtml");
    eq("second group has one edit tool", groups[1].querySelectorAll(".sv-tool").length, 1);
    assert(groups[1].textContent.indexOf("edit") !== -1, "second group should render the edit tool");
    eq("third group has one task tool", groups[2].querySelectorAll(".sv-tool").length, 1);
    assert(groups[2].textContent.indexOf("task") !== -1, "third group should render the task tool");
    // Text and reasoning must break runs and stay outside groups, in order.
    var kids = el.children;
    var idxText = kids.findIndex(function (n) { return n.classList.contains("sv-text") && n.textContent.indexOf("done") !== -1; });
    var idxReason = kids.findIndex(function (n) { return n.classList.contains("sv-reasoning"); });
    var idxText2 = kids.findIndex(function (n) { return n.classList.contains("sv-text") && n.textContent.indexOf("between") !== -1; });
    var idxG0 = kids.indexOf(groups[0]), idxG1 = kids.indexOf(groups[1]), idxG2 = kids.indexOf(groups[2]);
    assert(idxText > idxG0 && idxReason > idxText && idxG1 > idxReason && idxText2 > idxG1 && idxG2 > idxText2,
      "expected order: step/tool group -> text -> reasoning -> edit group -> text -> task group, got indexes " +
      JSON.stringify([idxG0, idxText, idxReason, idxG1, idxText2, idxG2]));

    // Real v2 fixture message: step-start, reasoning, text, tool bash, file, step-finish
    var fixture = fixtureMessage("msg_a_final");
    var elFinal = sessionMessageElement(fixture, null);
    eq("fixture msg_a_final emits one group", elFinal.querySelectorAll(".sv-tool-group").length, 1);
    eq("fixture group contains the bash tool", elFinal.querySelector(".sv-tool-group").querySelectorAll(".sv-tool").length, 1);
    assert(elFinal.querySelector(".sv-reasoning"), "fixture reasoning stays rendered outside the group");
    eq("fixture reasoning is NOT inside the group", elFinal.querySelector(".sv-tool-group").querySelector(".sv-reasoning"), null);
    var contentKids = elFinal.children.filter(function (n) {
      return !n.classList.contains("chat-copy-btn") && !n.classList.contains("chat-message-actions") &&
        !n.classList.contains("chat-message-role") && !n.classList.contains("sv-meta");
    });
    eq("fixture message-level rendering keeps six ordered content items", contentKids.length, 6);
    assert(contentKids[3].classList.contains("sv-tool-group"), "fixture group should sit at content index 3");
    return "OK: tools group across step boundaries; text/reasoning break runs";
  });

  // -------------------------------------------------------------------------
  await run("open_state_no_scroll_theft", function () {
    requireRenderer();
    var container = document.createElement("div");
    container.id = "session-viewer-body";
    container.scrollTop = 120;
    container.scrollHeight = 1000;
    container.clientHeight = 200; // 1000 - 120 - 200 = 680 -> NOT near bottom

    var msg1 = assistantMsg("msg_open_1", [
      toolPart("t1", "bash", "completed"),
      toolPart("t2", "read", "running"),
    ]);
    var node1 = sessionMessageElement(msg1, null);
    patchChatMessageList(container, [node1]);
    var group1 = container.querySelector(".sv-tool-group");
    assert(!!group1, "initial transcript should contain one group");
    eq("initial group has two tools", group1.querySelectorAll(".sv-tool").length, 2);
    assert(!!group1.querySelector(".sv-tool-group-running"), "initial group shows running indicator");
    // User expands the group AND one inner tool disclosure.
    group1.open = true;
    group1.querySelector(".sv-tool").open = true;
    var snap = captureOpenDetails(container);
    eq("captureOpenDetails captures group + nested inner tools", snap.length, 3);
    eq("snapshot open flags", snap.map(function (e) { return e.open; }), [true, true, false]);

    // Streaming update: last tool completes and a third tool is added.
    var msg2 = assistantMsg("msg_open_1", [
      toolPart("t1", "bash", "completed"),
      toolPart("t2", "read", "completed"),
      toolPart("t3", "edit", "completed"),
    ]);
    assert(sessionMessageSignature(msg1) !== sessionMessageSignature(msg2), "signature must change for the streaming update");
    var node2 = sessionMessageElement(msg2, null);
    var patchRes = patchChatMessageList(container, [node2]);
    eq("patcher updates the changed message in place", patchRes.updated, 1);
    eq("patcher saw not-near-bottom", patchRes.wasNearBottom, false);
    eq("no scroll theft while scrolled up", container.scrollTop, 120);
    restoreOpenDetails(container, snap);
    var group2 = container.querySelector(".sv-tool-group");
    eq("group stays open across update", group2.open, true);
    eq("nested inner tool stays open across update", group2.querySelector(".sv-tool").open, true);
    eq("group body updates live to three tools", group2.querySelectorAll(".sv-tool").length, 3);
    eq("group running indicator clears live", group2.querySelector(".sv-tool-group-running"), null);
    assert(group2.textContent.indexOf("+ 1 command, 1 read, 1 edit") !== -1,
      "group summary should update live, got " + JSON.stringify(group2.querySelector("summary").textContent));
    assert(group2.getAttribute("data-group-sig") !== group1.getAttribute("data-group-sig"),
      "data-group-sig should change across streaming update");
    eq("still no scroll theft after restore", container.scrollTop, 120);
    return "OK: nested details open state preserved, summary live, no scroll theft";
  });

  // -------------------------------------------------------------------------
  await run("a11y_copy_and_child_session_hooks", function () {
    requireRenderer();
    var msg = assistantMsg("msg_a11y", [
      textPart("tx_a11y", "Summary text"),
      toolPart("t1", "bash", "completed"),
      toolPart("t2", "task", "completed", { metadata: { sessionId: "ses_child_77" } }),
    ]);
    var el = sessionMessageElement(msg, null);
    var group = el.querySelector(".sv-tool-group");
    assert(!!group, "assistant message should emit a tool group");
    var summary = group.querySelector("summary.sv-tool-group-header");
    assert(!!summary, "group should have a .sv-tool-group-header summary");
    // Explicit a11y contract pinned by this card: role="button" + aria-label
    // whose accessible name includes the TUI summary text.
    eq("a11y role", summary.getAttribute("role"), "button");
    var label = summary.getAttribute("aria-label") || "";
    var a11yGroup = chatToolGroupItems(msg.content).find(function (it) { return it.kind === "group"; });
    var expected = chatToolGroupSummary(a11yGroup).text;
    assert(label.indexOf(expected) !== -1, "a11y aria-label should include TUI summary " + JSON.stringify(expected) + ", got " + JSON.stringify(label));
    assert(summary.textContent.indexOf(expected) !== -1, "visible summary should show " + JSON.stringify(expected));
    var child = group.querySelector('.sv-child-session-link[data-child-session-id="ses_child_77"]');
    assert(!!child, "child-session click hook should stay wired inside the group");
    eq("child-session link keeps data-session-id", child.getAttribute("data-session-id"), "ses_child_77");
    var copyBtn = el.querySelector(".chat-copy-btn");
    assert(!!copyBtn && copyBtn.chatCopyBound, "copy button should stay wired on grouped messages");
    return "OK: role/aria-label, child-session hook and copy button";
  });

  // -------------------------------------------------------------------------
  await run("perf_long_tool_run", function () {
    requireRenderer();
    var parts = [];
    var groupCount = 400;
    var toolsPerGroup = 5;
    for (var g = 0; g < groupCount; g++) {
      for (var t = 0; t < toolsPerGroup; t++) {
        parts.push(toolPart("p_" + g + "_" + t, t % 2 ? "bash" : "read", "completed"));
      }
      if (g < groupCount - 1) parts.push(textPart("sep_" + g, "step " + g));
    }
    var start = Date.now();
    var items = chatToolGroupItems(parts);
    var sigs = [];
    var totalCounted = 0;
    var rendered = "";
    for (var i = 0; i < items.length; i++) {
      if (items[i].kind !== "group") continue;
      sigs.push(chatToolGroupSignature(items[i]));
      totalCounted += chatToolGroupSummary(items[i]).total;
      rendered += sessionToolGroupHtml(items[i], null);
    }
    var elapsed = Date.now() - start;
    eq("large tool run forms 400 groups", sigs.length, groupCount);
    eq("all 2000 tools counted in summaries", totalCounted, groupCount * toolsPerGroup);
    eq("group signatures stable on recompute", sigs[0], chatToolGroupSignature(items[0]));
    var occurrences = rendered.split('class="sv-tool ').length - 1;
    assert(occurrences >= groupCount * toolsPerGroup,
      "group renderer should emit all 2000 per-part tool bodies, got " + occurrences);
    assert(elapsed < 10000, "grouping/summary/signature/render over 2000 tools took " + elapsed + "ms (bound 10000ms)");
    return "OK: " + groupCount + " groups / " + totalCounted + " tools in " + elapsed + "ms";
  });

  if (failures.length) {
    H.report("FAILURES:\n" + failures.join("\n"));
    throw new Error(failures.length + " tool-group DOM check(s) failed");
  }
})();

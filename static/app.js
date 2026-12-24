"use strict";
// opencode-board frontend: vanilla JS, no external dependencies (offline-friendly).

let currentUser = null;
let currentProjectId = null;
let currentBoard = null;
// Board reload coalescing: one in-flight load per project id (WS events,
// drop reloads and mutations often request the same refresh several times),
// plus a generation bumped by optimistic moves so a snapshot fetched before
// the move is dropped instead of rendering over it.
const boardLoadsInFlight = new Map();
let boardLoadGeneration = 0;
let allProjectsBoardGeneration = 0;
let currentCard = null;
let currentCardKind = null;
let allProviders = [];
let allModels = [];
let draggedCardId = null;
let lastSessionCardId = null;
let sessionViewerTimer = null;
let landingPollTimer = null;
// "Create task from this session" state: while the drawer is showing the
// new-card form for a not-yet-saved card, this holds its source link.
let pendingCreateFromSession = null;
let createTaskAbortController = null;
let createTaskGeneration = 0;
let highlightedCardId = null;
let liveSocket = null;
let liveReconnectDelayMs = 1000;
let liveReconnectTimer = null;
let liveDebounceTimer = null;
let livePendingEvent = null;
let liveIntentionalClose = false;
let coordinatorChatSendInFlight = false;
// True while the coordinator-chat POST has returned 202 pending: the
// turn is still running upstream (e.g. a silent tool/command), so the
// live transcript and busy state must stay visible until the
// reconciler's chat_message completion arrives.
let coordinatorChatPendingTurn = false;
let coordinatorChatReloadTimer = null;
let coordinatorChatQueue = [];
// Durable id of the pending turn (from the POST response or restored from
// the server's `turns`), so the optimistic bubble and Stop state survive a
// reload instead of living only in memory.
let coordinatorChatPendingTurnId = null;
// Server-backed queue: upstream inbox items for the visible session,
// proxied through the board and rendered alongside the local queue.
let coordinatorChatInboxItems = [];
// Provenance of the inbox items above (the project / coordinator session /
// upstream session they were fetched for), so inbox chips stay scoped to
// that target and never render in another project's or session's composer.
let coordinatorChatInboxProjectId = null;
let coordinatorChatInboxCoordinatorSessionId = null;
let coordinatorChatInboxSessionId = null;
// Bumped on every coordinator-chat project switch and at the start of
// every loadCoordinatorChat: a load whose captured generation is no
// longer current must drop its late results instead of rendering one
// project's transcript/globals into another project's chat.
let coordinatorChatGeneration = 0;
let providersModelsGeneration = 0;
const providersModelsInFlight = new Map();
let coordinatorChatSessions = [];
let activeCoordinatorSessionId = null;
let coordinatorChatSessionFilter = "";
let pendingChatAttachments = [];
let coordinatorChatBuiltins = [];
let coordinatorChatOpencodeAgents = [];
let nearBottom = true;
let sessionUpdateReloadTimer = null;
// Live per-part chat streaming (both chat surfaces). Each surface keeps
// its last full transcript plus the pure-reducer stream state; the
// coordinator surface additionally tracks the upstream session id so an
// event only ever merges into the transcript whose session it belongs to.
let sessionTranscriptMessages = [];
let sessionStreamState = chatStreamStateInit("");
let coordinatorTranscriptMessages = [];
let coordinatorStreamState = chatStreamStateInit("");
let coordinatorUpstreamSessionId = "";
// Paginated transcripts: OpenCode returns the newest page (50) first with a
// `cursor.next` for older history. Each surface remembers the next cursor of
// the oldest page it has loaded plus an in-flight guard, so scrolling near
// the top loads older pages exactly once and merges them into the live
// transcript instead of replacing it.
let coordinatorChatNextCursor = null;
let sessionChatNextCursor = null;
// The transcript URL the session cursor belongs to (card, child session or
// standalone session) so a cursor is never applied to a different view.
let sessionChatCursorUrl = null;
// Bumped for every session-viewer transcript load (and when its chat tab
// closes): a late response from a card/session the viewer has left must
// never overwrite the transcript/stream state of the new view.
let sessionLoadGeneration = 0;
// Generation of the load currently in flight (0 / non-matching once it has
// settled or been invalidated): lets a tab switch mark only a tab whose
// load was actually interrupted as needing a refresh on return.
let sessionLoadPendingGeneration = 0;
let coordinatorChatLoadingOlder = false;
let sessionChatLoadingOlder = false;
let liveHasConnected = false;
let sessionGatesRefreshTimer = null;
// Chat parity (OPENCO-18): shared chat-shell state. Drafts are keyed per
// card session / coordinator project so switching cards never leaks or
// loses composer text; they also persist in localStorage.
const sessionChatDrafts = {};
const sessionDrafts = sessionChatDrafts;
let pendingSessionAttachments = [];
let sessionChatSendInFlight = false;
let sessionChatRunning = false;
// Live activity indicator state (both chat surfaces): the current step
// label ("Thinking…", "Running bash…", "Reconnecting…", …), when the
// turn started, and when the last real stream activity arrived. A 1s
// ticker re-renders the elapsed/last-activity hint from this state so a
// long wait never looks frozen, and ticks off to idle when it stops.
let chatActivityTicker = null;
let coordinatorChatActivityState = { active: false, kind: "", label: "", startedAt: 0, lastActivityAt: 0, reconnectOnly: false };
let sessionChatActivityState = { active: false, kind: "", label: "", startedAt: 0, lastActivityAt: 0, reconnectOnly: false };
// WebUI composer parity: messages sent while the agent is busy queue
// here (visible + removable) and flush in order once idle.
let sessionChatQueue = [];
let sessionChatSendDepth = 0;
let cardDrawerReturnFocusEl = null;
let cardDrawerInertEntries = null;
let lastSessionDraftCardId = null;

// BEGIN chat-tabs-pure
// Pure, DOM-free tab state for the always-visible top chat frame. This block
// is extracted and executed by tests/chat_tabs_layout.rs under node/gjs, so
// keep it self-contained (no DOM, no app.js globals).
function chatTabsString() {
  for (let i = 0; i < arguments.length; i += 1) {
    const value = arguments[i];
    if (typeof value === "string" && value.trim()) return value.trim();
  }
  return "";
}

function chatTabsLabel(tab) {
  if (!tab || typeof tab !== "object") return "";
  const id = chatTabsString(tab.id);
  const kind = chatTabsString(tab.kind);
  if (kind === "coordinator" || id === "coordinator") return "Coordinator";
  const key = chatTabsString(tab.ticket_key, tab.ticketKey);
  const title = chatTabsString(tab.title);
  if (key && title) return key + " · " + title;
  if (key) return key;
  if (title) return title;
  const label = chatTabsString(tab.label);
  if (label) return label;
  return id;
}

function chatTabsStateInit() {
  return {
    tabs: [{
      id: "coordinator",
      kind: "coordinator",
      label: "Coordinator",
      closable: false,
      active: true,
      messages: [],
      draft: "",
      attachments: [],
      scrollTop: 0,
    }],
    activeId: "coordinator",
  };
}

function chatTabsActive(state) {
  const tabs = state && Array.isArray(state.tabs) ? state.tabs : [];
  if (!tabs.length) return null;
  const id = state && state.activeId != null ? String(state.activeId) : "";
  for (let i = 0; i < tabs.length; i += 1) {
    if (tabs[i] && String(tabs[i].id) === id) return tabs[i];
  }
  for (let i = 0; i < tabs.length; i += 1) {
    if (tabs[i] && tabs[i].active) return tabs[i];
  }
  return tabs[0] || null;
}

function chatTabsSetActive(state, id) {
  const targetId = String(id == null ? "" : id);
  const tabs = state && Array.isArray(state.tabs) ? state.tabs : [];
  let chosen = null;
  for (let i = 0; i < tabs.length; i += 1) {
    if (tabs[i] && String(tabs[i].id) === targetId) {
      chosen = tabs[i];
      break;
    }
  }
  if (!chosen) return chatTabsActive(state);
  for (let i = 0; i < tabs.length; i += 1) {
    if (tabs[i]) tabs[i].active = tabs[i] === chosen;
  }
  state.activeId = chosen.id;
  return chosen;
}

function chatTabsOpen(state, tab) {
  if (!state || typeof state !== "object") return null;
  if (!Array.isArray(state.tabs)) state.tabs = [];
  const raw = tab && typeof tab === "object" ? tab : {};
  const id = chatTabsString(raw.id);
  if (!id) return chatTabsActive(state);
  let existing = null;
  for (let i = 0; i < state.tabs.length; i += 1) {
    if (state.tabs[i] && String(state.tabs[i].id) === id) {
      existing = state.tabs[i];
      break;
    }
  }
  if (existing) {
    // Reopening focuses the live tab and only refreshes metadata/label;
    // runtime state (messages/draft/attachments/scrollTop) is preserved.
    ["kind", "ticket_key", "ticketKey", "title"].forEach((field) => {
      if (raw[field] !== undefined) existing[field] = raw[field];
    });
    if (raw.closable !== undefined) existing.closable = !!raw.closable;
    existing.label = chatTabsLabel(existing);
    return chatTabsSetActive(state, existing.id);
  }
  const kind = chatTabsString(raw.kind) || "session";
  const closable =
    raw.closable !== undefined
      ? !!raw.closable
      : kind !== "coordinator" && id !== "coordinator";
  const created = {
    id: id,
    kind: kind,
    label: chatTabsLabel(raw),
    closable: closable,
    active: false,
    messages: Array.isArray(raw.messages) ? raw.messages : [],
    draft: typeof raw.draft === "string" ? raw.draft : "",
    attachments: Array.isArray(raw.attachments) ? raw.attachments : [],
    scrollTop: typeof raw.scrollTop === "number" ? raw.scrollTop : 0,
  };
  Object.keys(raw).forEach((key) => {
    if (!(key in created) && key !== "active") created[key] = raw[key];
  });
  state.tabs.push(created);
  return chatTabsSetActive(state, created.id);
}

function chatTabsActivate(state, id) {
  if (!state || !Array.isArray(state.tabs)) return null;
  const target = chatTabsString(id);
  if (!target) return chatTabsActive(state);
  let found = null;
  for (let i = 0; i < state.tabs.length; i += 1) {
    if (state.tabs[i] && String(state.tabs[i].id) === target) {
      found = state.tabs[i];
      break;
    }
  }
  if (!found) return chatTabsActive(state);
  return chatTabsSetActive(state, target);
}

function chatTabsClose(state, id) {
  if (!state || !Array.isArray(state.tabs)) return false;
  const target = chatTabsString(id);
  if (!target) return false;
  let index = -1;
  for (let i = 0; i < state.tabs.length; i += 1) {
    if (state.tabs[i] && String(state.tabs[i].id) === target) {
      index = i;
      break;
    }
  }
  if (index < 0) return false;
  const tab = state.tabs[index];
  if (
    !tab ||
    tab.closable === false ||
    tab.kind === "coordinator" ||
    tab.id === "coordinator"
  ) {
    return false;
  }
  const wasActive = state.activeId === tab.id || tab.active === true;
  state.tabs.splice(index, 1);
  if (wasActive) {
    let fallback = null;
    // Prefer the left neighbor, then the right neighbor, then coordinator.
    for (let i = index - 1; i >= 0; i -= 1) {
      if (state.tabs[i]) {
        fallback = state.tabs[i];
        break;
      }
    }
    if (!fallback && state.tabs[index]) fallback = state.tabs[index];
    if (!fallback) {
      for (let i = 0; i < state.tabs.length; i += 1) {
        if (state.tabs[i] && String(state.tabs[i].id) === "coordinator") {
          fallback = state.tabs[i];
          break;
        }
      }
    }
    if (!fallback) fallback = state.tabs[0] || null;
    if (fallback) chatTabsSetActive(state, fallback.id);
    else state.activeId = "";
  }
  return true;
}
// END chat-tabs-pure

let chatTabsState = chatTabsStateInit();

function loadChatDraftsFromStorage() {
  try {
    const raw = localStorage.getItem("opencode-board-chat-drafts");
    if (raw) {
      const parsed = JSON.parse(raw);
      if (parsed && typeof parsed === "object") Object.assign(sessionChatDrafts, parsed);
    }
  } catch (e) { /* storage unavailable: in-memory drafts only */ }
}

function persistChatDrafts() {
  try {
    localStorage.setItem("opencode-board-chat-drafts", JSON.stringify(sessionChatDrafts));
  } catch (e) { /* storage unavailable: in-memory drafts only */ }
}

function saveChatDraft(key, text, attachments) {
  if (!key) return;
  const atts = (attachments || []).map((a) => ({
    name: a.name || "attachment",
    mime: a.mime || "application/octet-stream",
    data_base64: a.data_base64 || "",
  }));
  if ((text && String(text).trim()) || atts.length > 0) {
    sessionChatDrafts[key] = { text: text || "", attachments: atts };
  } else {
    delete sessionChatDrafts[key];
  }
  persistChatDrafts();
}

function loadChatDraft(key) {
  const draft = key ? sessionChatDrafts[key] : null;
  if (!draft) return { text: "", attachments: [] };
  return {
    text: draft.text || "",
    attachments: Array.isArray(draft.attachments) ? draft.attachments.slice() : [],
  };
}

function clearChatDraft(key) {
  if (!key) return;
  delete sessionChatDrafts[key];
  persistChatDrafts();
}

function sessionDraftKey(cardId) {
  const id = cardId || activeSessionChatCardId() || (currentCard && currentCard.id) || lastSessionCardId;
  return id ? "session:" + id : null;
}

function coordinatorDraftKey(projectId, coordinatorSessionId) {
  const id = projectId || currentProjectId;
  if (!id) return null;
  // Drafts are per coordinator session so switching sessions neither
  // leaks nor loses composer text. An explicitly captured session id
  // (from submit/switch time) always wins; the live active session is
  // only used for the currently selected project — never mixed with a
  // different project's id (stale during a project switch).
  const sid = coordinatorSessionId !== undefined
    ? coordinatorSessionId
    : (String(id) === String(currentProjectId || "") ? activeCoordinatorSessionId : null);
  return sid ? "coordinator:" + id + ":" + sid : "coordinator:" + id;
}

// The coordinator queue is a durable outbox: each entry captures its own
// project/session target at submit time, so persisting the whole queue and
// restoring it after a reload keeps messages that were typed while a turn
// was running (they flush, in order, to their captured target).
const COORDINATOR_QUEUE_STORAGE_KEY = "opencode-board-coordinator-queues";

function newCoordinatorQueueEntryId() {
  try {
    if (typeof crypto !== "undefined" && crypto.randomUUID) return crypto.randomUUID();
  } catch (e) { /* fall through to the time-based id */ }
  return "q" + Date.now().toString(36) + "-" + Math.random().toString(36).slice(2);
}

function loadCoordinatorQueuesFromStorage() {
  try {
    const raw = localStorage.getItem(COORDINATOR_QUEUE_STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed : [];
  } catch (e) {
    return [];
  }
}

function saveCoordinatorChatQueue() {
  try {
    localStorage.setItem(
      COORDINATOR_QUEUE_STORAGE_KEY,
      JSON.stringify(coordinatorChatQueue)
    );
  } catch (e) { /* storage unavailable: in-memory queue only */ }
}

function restoreCoordinatorChatQueue() {
  const stored = loadCoordinatorQueuesFromStorage();
  if (!stored.length) return;
  const known = new Set(
    coordinatorChatQueue.map((entry) => entry && entry.id).filter(Boolean)
  );
  let added = false;
  stored.forEach((entry) => {
    if (!entry || !entry.message || !entry.projectId) return;
    if (entry.id && known.has(entry.id)) return;
    if (entry.id) known.add(entry.id);
    coordinatorChatQueue.push(entry);
    added = true;
  });
  if (added) renderCoordinatorChatQueue();
}

// The card-session queue is the same kind of durable outbox, keyed by card
// id: each entry flushes only to the card it was queued for, and persisting
// it means a reload mid-turn does not lose follow-ups typed while the agent
// was busy.
const SESSION_QUEUE_STORAGE_KEY = "opencode-board-session-queues";

function loadSessionQueuesFromStorage() {
  try {
    const raw = localStorage.getItem(SESSION_QUEUE_STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed : [];
  } catch (e) {
    return [];
  }
}

function saveSessionChatQueue() {
  try {
    localStorage.setItem(
      SESSION_QUEUE_STORAGE_KEY,
      JSON.stringify(sessionChatQueue)
    );
  } catch (e) { /* storage unavailable: in-memory queue only */ }
}

function sessionQueueEntrySignature(entry) {
  const files = (entry && entry.files) || [];
  return [
    entry && entry.cardId ? String(entry.cardId) : "",
    entry && entry.text ? String(entry.text) : "",
    files.map((f) => (f && f.name) || "").join(","),
  ].join("\n");
}

function restoreSessionChatQueue() {
  const stored = loadSessionQueuesFromStorage();
  if (!stored.length) return;
  const knownIds = new Set(
    sessionChatQueue.map((entry) => entry && entry.id).filter(Boolean)
  );
  const knownSignatures = new Set(sessionChatQueue.map(sessionQueueEntrySignature));
  let added = false;
  stored.forEach((entry) => {
    if (!entry || !entry.cardId) return;
    if (!entry.text && !(entry.files && entry.files.length)) return;
    if (entry.id && knownIds.has(entry.id)) return;
    const signature = sessionQueueEntrySignature(entry);
    if (!entry.id && knownSignatures.has(signature)) return;
    if (entry.id) knownIds.add(entry.id);
    knownSignatures.add(signature);
    if (!entry.id) entry.id = newCoordinatorQueueEntryId();
    if (!Array.isArray(entry.files)) entry.files = [];
    sessionChatQueue.push(entry);
    added = true;
  });
  if (added) {
    saveSessionChatQueue();
    renderSessionChatQueue();
  }
}

loadChatDraftsFromStorage();

// Board search / label / assigned-agent filters (client-side) and the
// aggregated All-projects view. `currentBoard` always holds the unfiltered
// board; filtering only affects what renderBoard() displays.
const ALL_PROJECTS_ID = "all-projects";
const ALL_PROJECTS_VIEW_ID = "all-projects";
const UNASSIGNED_AGENT_FILTER = "__unassigned__";
const BOARD_LIST_KINDS = [
  { kind: "backlog", name: "Backlog" },
  { kind: "ready", name: "Ready" },
  { kind: "in_progress", name: "In Progress" },
  { kind: "review", name: "Review" },
  { kind: "done", name: "Done" },
  { kind: "blocked", name: "Blocked" },
];
let isAllProjectsView = false;
let boardViewMode = "project"; // "project" | "all-projects"
let allProjects = [];
let projectsLoadInFlight = null;
let projectsLoadGeneration = 0;
let projectSelectionGeneration = 0;
let allProjectsBoard = null;
let projectNameById = {};
let projectDirectoryById = {};
let latestPermissions = [];
let latestQuestions = [];
let agentsByProjectId = {};
let boardFilterText = "";
let boardFilterLabels = new Set();
let boardFilterAgentId = "";
let pendingFilterClearBeforeDrag = null;
let filterText = ""; // mirror of boardFilterText, kept in sync by setBoardFilterText
let boardSortField = "";
let boardSortDirection = "";

function $(id) { return document.getElementById(id); }

function setMessage(text) {
  const el = $("app-message");
  if (el) el.textContent = text || "";
}

function escapeHtml(value) {
  return String(value == null ? "" : value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

// Chat fade-in: only messages not seen before in a container get the
// .chat-enter class (a quick 160ms fade, see style.css), so history
// re-renders and session polling never re-animate existing messages.
// The first render into a container just seeds the seen set.
const seenChatMessages = new WeakMap();

// Session-viewer messages: only NEW messages get .msg-enter (see
// style.css @keyframes msg-fade-in). Coexists with the .chat-enter
// system above used for coordinator chat / comments.
const seenMsgIds = new Set();

function msgEnter(key) {
  if (seenMsgIds.has(key)) return "";
  seenMsgIds.add(key);
  return " msg-enter";
}

function chatMessageKey(el, index) {
  // Prefer a durable key when the node has one (typing indicator,
  // optimistic bubbles): index-derived keys shift whenever a sibling is
  // inserted or removed, which would replay the fade on unchanged nodes.
  const durable = el && el.dataset ? String(el.dataset.chatKey || "") : "";
  if (durable) return "k:" + durable;
  const cls = String(el.className || "").split(/\s+/)[0] || "";
  const text = String(el.textContent || "").replace(/\s+/g, " ").trim().slice(0, 60);
  return index + "|" + cls + "|" + text;
}

function fadeInNewChatMessages(container, selector) {
  if (!container) return;
  const els = Array.from(container.querySelectorAll(selector));
  const seen = seenChatMessages.get(container);
  if (!seen) {
    seenChatMessages.set(container, new Set(els.map((el, i) => chatMessageKey(el, i))));
    return;
  }
  els.forEach((el, i) => {
    const key = chatMessageKey(el, i);
    if (!seen.has(key)) el.classList.add("chat-enter");
    seen.add(key);
  });
}

// ---------------------------------------------------------------------------
// Shared chat shell helpers (chat parity 2/6 + 3/6): one incremental
// patching/scroll/composer behaviour for coordinator chat and card
// sessions. The fast live path merges per-part `session_event`s into each
// surface's transcript; `session_update` / `chat_partial`, gap/epoch resyncs
// and the slow safety-net poll only reconcile the full history. Patching
// preserves scroll position and open <details> state so refreshes never
// steal the user's place.

function chatShellNearBottom(el) {
  if (!el) return true;
  return el.scrollHeight - el.scrollTop - el.clientHeight < 80;
}

function chatShellScrollToBottom(el) {
  if (el) el.scrollTop = el.scrollHeight;
}

function chatSigOf(value) {
  let s = "";
  try { s = typeof value === "string" ? value : JSON.stringify(value == null ? "" : value); }
  catch (e) { s = String(value == null ? "" : value); }
  let h = 5381;
  for (let i = 0; i < s.length; i++) {
    h = ((h << 5) + h + s.charCodeAt(i)) | 0;
  }
  return String(h) + ":" + s.length;
}

function setChatJumpLatestVisible(buttonId, visible) {
  const btn = buttonId ? $(buttonId) : null;
  if (btn) btn.hidden = !visible;
}

// Keyboard access for the scrollable transcript regions on both surfaces:
// End jumps to the latest message, Home returns to the top, and native
// <details>/<summary> keeps expand/collapse reachable with Enter/Space.
function bindTranscriptKeyboard(el, jumpButtonId) {
  if (!el || el.dataset.transcriptKeysBound) return;
  el.dataset.transcriptKeysBound = "1";
  el.addEventListener("keydown", (event) => {
    const target = event.target;
    if (
      target && target.closest &&
      target.closest("input, textarea, select, [contenteditable='true']")
    ) return;
    if (event.key === "End") {
      event.preventDefault();
      chatShellScrollToBottom(el);
      setChatJumpLatestVisible(jumpButtonId, false);
    } else if (event.key === "Home") {
      event.preventDefault();
      el.scrollTop = 0;
    }
  });
}

// Clipboard helper for code-block copy buttons: shares the chat copy helper
// (navigator.clipboard with a hidden-textarea fallback for insecure LAN HTTP
// contexts) but keeps the reject-on-failure contract its caller expects.
function copyTextToClipboard(text) {
  return copyChatText(text).then((ok) => {
    if (!ok) throw new Error("copy command failed");
    return true;
  });
}

// chat-pure:patch:start
// Pure decision step for incremental transcript patching: given the current
// (key, signature) pairs and the desired ones, say which desired entries are
// reused untouched, which change in place, which are new, and which stale
// entries disappear. No DOM access, so the long-transcript guard test can
// prove a poll never re-renders unchanged messages.
function chatPatchDecisions(existingPairs, desiredPairs) {
  const existing = new Map();
  for (const pair of existingPairs || []) {
    if (!pair || !pair.key) continue;
    if (!existing.has(pair.key)) existing.set(pair.key, pair.sig || "");
  }
  const decisions = [];
  for (const pair of desiredPairs || []) {
    const key = pair && pair.key ? pair.key : "";
    const sig = pair && pair.sig ? pair.sig : "";
    if (!key || !existing.has(key)) decisions.push({ key, action: "add" });
    else if (existing.get(key) !== sig) decisions.push({ key, action: "update" });
    else decisions.push({ key, action: "reuse" });
  }
  const desiredKeys = new Set();
  for (const pair of desiredPairs || []) if (pair && pair.key) desiredKeys.add(pair.key);
  const remove = [];
  for (const key of existing.keys()) if (!desiredKeys.has(key)) remove.push(key);
  return { decisions, remove };
}

// A message node can be left exactly as-is when its rendered signature still
// matches: no Markdown re-render, no innerHTML parse, no DOM work.
function chatNodeReusable(existingSig, desiredSig) {
  const existing = String(existingSig || "");
  return existing !== "" && existing === String(desiredSig || "");
}
// chat-pure:patch:end

// Incrementally reconcile `container`'s message children with
// `desiredNodes` (elements carrying dataset.chatKey/chatSig): unchanged
// nodes are left untouched, changed nodes update in place (open
// <details> state preserved), new nodes insert before the first
// [data-chat-preserve] trailing slot (inline permissions/questions,
// typing/optimistic nodes). Scroll is only forced when the user was
// already near the bottom; otherwise a jump-to-latest affordance shows.
function patchChatMessageList(container, desiredNodes, options) {
  const opts = options || {};
  if (!container) return { added: 0, updated: 0, reused: 0, removed: 0, changed: [], wasNearBottom: true };
  const wasNearBottom = chatShellNearBottom(container);
  const desired = (desiredNodes || []).filter(Boolean);
  const existingByKey = new Map();
  const existingPairs = [];
  for (const child of Array.from(container.children)) {
    const key = child.dataset ? child.dataset.chatKey : null;
    if (!key || child.hasAttribute("data-chat-preserve")) continue;
    if (existingByKey.has(key)) continue;
    existingByKey.set(key, child);
    existingPairs.push({ key, sig: child.dataset.chatSig || "" });
  }
  const desiredPairs = desired.map((node) => ({
    key: node.dataset.chatKey || "",
    sig: node.dataset.chatSig || "",
  }));
  const plan = chatPatchDecisions(existingPairs, desiredPairs);
  const anchor = container.querySelector(":scope > [data-chat-preserve]") || null;
  // Common case: the current messages are already a prefix of the desired
  // order (steady-state poll or an append). Then reuse/update in place and
  // only insert the new tail before the preserve slot -- no node moves.
  const existingKeys = existingPairs.map((pair) => pair.key);
  const removalIsHarmless = (key) => {
    const child = existingByKey.get(key);
    return !child || child.hasAttribute("data-chat-preserve") ||
      (opts.keepOptimistic && child.hasAttribute("data-chat-optimistic"));
  };
  const orderedPrefix =
    plan.remove.every(removalIsHarmless) &&
    existingKeys.length <= desired.length &&
    existingKeys.every((key, index) => (desired[index].dataset.chatKey || "") === key);
  let insertCursor = anchor;
  let added = 0;
  let updated = 0;
  let reused = 0;
  const changed = [];
  desired.forEach((node, index) => {
    const decision = plan.decisions[index] || { action: "add" };
    const key = node.dataset.chatKey || "";
    const existing = key ? existingByKey.get(key) : null;
    if (existing) {
      if (decision.action === "update") {
        const openIndexes = [];
        existing.querySelectorAll("details").forEach((d, i) => { if (d.open) openIndexes.push(i); });
        existing.innerHTML = node.innerHTML;
        existing.className = node.className;
        const details = existing.querySelectorAll("details");
        openIndexes.forEach((i) => { if (details[i]) details[i].open = true; });
        existing.dataset.chatSig = node.dataset.chatSig || "";
        updated += 1;
        changed.push(existing);
      } else {
        reused += 1;
      }
      if (!orderedPrefix) {
        container.insertBefore(existing, insertCursor);
        insertCursor = existing.nextSibling;
      }
      return;
    }
    added += 1;
    if (opts.enterClass) node.classList.add(opts.enterClass);
    container.insertBefore(node, insertCursor);
    insertCursor = node.nextSibling;
  });
  // Remove stale message nodes (not desired, not preserved). Optimistic
  // nodes survive while a send is in flight so they are not flickered
  // away by a poll that lands before the server echo.
  let removed = 0;
  for (const key of plan.remove) {
    const child = existingByKey.get(key);
    if (!child) continue;
    if (child.hasAttribute("data-chat-preserve")) continue;
    if (opts.keepOptimistic && child.hasAttribute("data-chat-optimistic")) continue;
    child.remove();
    removed += 1;
  }
  if (container.id === "coordinator-chat-messages") {
    nearBottom = chatShellNearBottom(container);
  }
  if (wasNearBottom) {
    chatShellScrollToBottom(container);
    if (opts.jumpButtonId) setChatJumpLatestVisible(opts.jumpButtonId, false);
  } else if (added > 0 && opts.jumpButtonId) {
    setChatJumpLatestVisible(opts.jumpButtonId, true);
  }
  return { added, updated, reused, removed, changed, wasNearBottom };
}

// Message/code copy affordances (transcript UX): one clipboard helper with
// the modern API plus a legacy fallback, a per-message button appended by
// sessionMessageElement, and code-block buttons decorated after markdown
// renders (markdownLite itself stays unchanged for description previews).
function copyChatText(text) {
  const value = String(text == null ? "" : text);
  if (!value) return Promise.resolve(false);
  try {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      return navigator.clipboard.writeText(value)
        .then(() => true, () => copyChatTextFallback(value));
    }
  } catch (e) {
    // Clipboard API unavailable/blocked: fall through to the legacy path.
  }
  return Promise.resolve(copyChatTextFallback(value));
}

function copyChatTextFallback(text) {
  try {
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.top = "-1000px";
    area.style.opacity = "0";
    document.body.appendChild(area);
    area.select();
    const ok = document.execCommand("copy");
    area.remove();
    return !!ok;
  } catch (e) {
    return false;
  }
}

// BEGIN open-in-opencode-pure
// DOM-free builders for the shared "Open in OpenCode" chat-header control.
// Kept self-contained so tests/open_in_opencode_ui.rs can extract and run
// them under node/gjs.
function shellQuoteArg(value) {
  const text = String(value == null ? "" : value);
  if (!text) return "";
  if (/^[A-Za-z0-9_@%+=:,./-]+$/.test(text)) return text;
  return "'" + text.replace(/'/g, "'\\''") + "'";
}

function openInOpenCodeDeepLink(sessionId) {
  const id = String(sessionId == null ? "" : sessionId).trim();
  return id ? "opencode://session/" + encodeURIComponent(id) : "";
}

function openInOpenCodeCliCommand(sessionId, directory) {
  const id = String(sessionId == null ? "" : sessionId).trim();
  if (!id) return "";
  let command = "opencode --session " + shellQuoteArg(id);
  const dir = String(directory == null ? "" : directory).trim();
  if (dir) command += " " + shellQuoteArg(dir);
  return command;
}

function openInOpenCodeDesktopStatus(sessionId, state) {
  const id = String(sessionId == null ? "" : sessionId).trim();
  if (state === "missing" || !id) return "No OpenCode session id yet for this chat.";
  if (state === "opening") return "Opening OpenCode Desktop…";
  if (state === "opened") return "Opened in OpenCode Desktop.";
  return "No response from OpenCode Desktop — make sure it is installed, the opencode:// handler is registered, and Desktop is connected to this server. Use Copy CLI command instead.";
}

// Trigger the custom-scheme deep link through a real anchor activation (which
// browsers and embedded webviews treat as a user-initiated navigation), and
// fall back to window.open/location only if the anchor path throws. Returns
// `{ ok, href, via }` so the caller can surface visible feedback on failure.
function openInOpenCodeDesktopLaunch(sessionId, env) {
  const href = openInOpenCodeDeepLink(sessionId);
  if (!href) return { ok: false, href: "", via: "none" };
  const hasEnv = env && typeof env === "object";
  const doc = hasEnv
    ? (env.document || null)
    : (typeof document !== "undefined" ? document : null);
  const win = hasEnv
    ? (env.window || null)
    : (typeof window !== "undefined" ? window : null);
  let anchor = null;
  if (doc && typeof doc.createElement === "function" && doc.body) {
    try {
      anchor = doc.createElement("a");
      if (typeof anchor.setAttribute === "function") anchor.setAttribute("href", href);
      anchor.href = href;
      if (anchor.style) anchor.style.display = "none";
      doc.body.appendChild(anchor);
      anchor.click();
      if (anchor.parentNode) anchor.parentNode.removeChild(anchor);
      else if (typeof anchor.remove === "function") anchor.remove();
      return { ok: true, href, via: "anchor" };
    } catch (e) {
      if (anchor) {
        try {
          if (anchor.parentNode) anchor.parentNode.removeChild(anchor);
          else if (typeof anchor.remove === "function") anchor.remove();
        } catch (_) { /* ignore cleanup failure */ }
      }
    }
  }
  if (win) {
    try {
      if (typeof win.open === "function") {
        win.open(href, "_self");
        return { ok: true, href, via: "window.open" };
      }
      if (win.location) {
        win.location.href = href;
        return { ok: true, href, via: "location" };
      }
    } catch (_) { /* fall through to failure */ }
  }
  return { ok: false, href, via: "none" };
}
// END open-in-opencode-pure

// BEGIN notifications-pure
// Pure, DOM-free helpers for the header notifications dropdown. Kept
// self-contained so tests/notifications_ui.rs can extract and run this block
// under node/gjs (only the shared `asArray` helper is assumed).
// gjs freezes console and routes console.log to stderr while the pure-helper
// harness reads stdout; shadow it with a print-backed console under gjs only.
var console = (
  typeof imports === "object" &&
  typeof document === "undefined" &&
  typeof print === "function"
)
  ? {
      log: function () {
        const parts = [];
        for (let i = 0; i < arguments.length; i += 1) parts.push(String(arguments[i]));
        print(parts.join(" "));
      },
    }
  : (typeof globalThis !== "undefined" && globalThis.console) || console;
function notifString() {
  for (let i = 0; i < arguments.length; i += 1) {
    const value = arguments[i];
    if (typeof value === "string" && value.trim()) return value.trim();
    if (typeof value === "number" && Number.isFinite(value)) return String(value);
  }
  return "";
}

function notifCardSessionIds(card) {
  if (!card || typeof card !== "object") return [];
  const raw = [card.session_id, card.sessionId, card.sessionID, card.session];
  const ids = [];
  for (const value of raw) {
    const id = notifString(value);
    if (id && ids.indexOf(id) === -1) ids.push(id);
  }
  return ids;
}

function notifRequestSessionIds(item) {
  if (!item || typeof item !== "object") return [];
  const raw = [item.sessionID, item.sessionId, item.session_id, item.session];
  const ids = [];
  for (const value of raw) {
    const id = notifString(value);
    if (id && ids.indexOf(id) === -1) ids.push(id);
  }
  return ids;
}

function notifFindCard(allCards, item) {
  if (!Array.isArray(allCards)) return null;
  const sessionIds = notifRequestSessionIds(item);
  if (sessionIds.length) {
    for (const card of allCards) {
      if (!card || typeof card !== "object") continue;
      const cardIds = notifCardSessionIds(card);
      for (const sid of sessionIds) {
        if (cardIds.indexOf(sid) !== -1) return card;
      }
    }
  }
  const requestCardId = notifString(item && (item.card_id || item.cardId));
  if (requestCardId) {
    const byId = allCards.find((card) =>
      card && typeof card === "object" && notifString(card.id, card.card_id) === requestCardId
    );
    if (byId) return byId;
  }
  const requestCardTitle = notifString(item && (item.card_title || item.cardTitle));
  if (requestCardTitle) {
    const byTitle = allCards.find((card) =>
      card && typeof card === "object" && notifString(card.title, card.name) === requestCardTitle
    );
    if (byTitle) return byTitle;
  }
  return null;
}

function notifProjectName(projectId, explicitName, projectNames) {
  const id = notifString(projectId);
  const names = projectNames && typeof projectNames === "object" && !Array.isArray(projectNames)
    ? projectNames
    : {};
  if (id && names[id]) return notifString(names[id]);
  return notifString(explicitName);
}

// Shared card/context mapping for permission and question requests.
function notifRequestDetails(item, allCards, projectNames) {
  const request = item && typeof item === "object" ? item : {};
  const card = notifFindCard(allCards, request);
  const requestId = notifString(request.id, request.requestID, request.requestId, request.request_id);
  const sessionId = notifString(
    request.sessionID,
    request.sessionId,
    request.session_id,
    request.session,
    card ? notifCardSessionIds(card)[0] : ""
  );
  const cardId = notifString(card && (card.id || card.card_id), request.card_id, request.cardId);
  const cardTitle = notifString(card && (card.title || card.name), request.card_title, request.cardTitle);
  const ticketKey = notifString(card && (card.ticket_key || card.ticketKey), request.ticket_key, request.ticketKey);
  const projectId = notifString(card && (card.project_id || card.projectId), request.project_id, request.projectId);
  const projectName = notifProjectName(
    projectId,
    (card && (card.project_name || card.projectName)) || request.project_name || request.projectName,
    projectNames
  );
  return { requestId, sessionId, cardId, cardTitle, ticketKey, projectId, projectName };
}

function reviewCardsFromBoard(board) {
  if (!board || typeof board !== "object") return [];
  const lists = asArray(board, ["lists"]);
  const reviewCards = [];
  for (const list of lists) {
    if (!list || typeof list !== "object") continue;
    const kind = notifString(list.kind, list.list_kind);
    if (kind !== "review") continue;
    const cards = asArray(list, ["cards"]);
    for (const card of cards) {
      if (card && typeof card === "object") reviewCards.push(card);
    }
  }
  return reviewCards;
}

function buildNotifications(input) {
  if (!input || typeof input !== "object") return [];
  const permissions = asArray(input.permissions, ["permissions", "requests"]);
  const questions = asArray(input.questions, ["questions", "forms"]);
  const reviewCards = asArray(input.reviewCards, ["reviewCards"]);
  const allCards = asArray(input.allCards, ["allCards", "cards"]);
  const projectNames = input.projectNames && typeof input.projectNames === "object" && !Array.isArray(input.projectNames)
    ? input.projectNames
    : {};
  const items = [];
  const seenIds = {};

  const uniqueId = (base) => {
    let id = base;
    let n = 1;
    while (seenIds[id]) {
      n += 1;
      id = base + ":" + n;
    }
    seenIds[id] = true;
    return id;
  };

  const makeContext = (typeLabel, projectId, projectName, ticketKey, cardTitle, sessionId, requestId) => {
    const parts = [];
    if (projectName) parts.push(projectName);
    else if (projectId) parts.push(projectId);
    if (ticketKey) parts.push(ticketKey);
    if (cardTitle) parts.push(cardTitle);
    if (sessionId) parts.push("session " + sessionId);
    if (requestId && parts.length < 3) parts.push("request " + requestId);
    if (!parts.length) parts.push(typeLabel);
    return parts.join(" · ");
  };

  const pushItem = (type, typeLabel, summary, details, idBase) => {
    items.push({
      id: uniqueId(idBase),
      type,
      typeLabel,
      summary,
      projectId: details.projectId,
      projectName: details.projectName,
      cardId: details.cardId,
      cardTitle: details.cardTitle,
      ticketKey: details.ticketKey,
      sessionId: details.sessionId,
      requestId: details.requestId,
      context: makeContext(
        typeLabel,
        details.projectId,
        details.projectName,
        details.ticketKey,
        details.cardTitle,
        details.sessionId,
        details.requestId
      ),
    });
  };

  for (let i = 0; i < permissions.length; i += 1) {
    const perm = permissions[i] && typeof permissions[i] === "object" ? permissions[i] : {};
    const details = notifRequestDetails(perm, allCards, projectNames);
    const summary = notifString(perm.permission, perm.action, perm.pattern, perm.type) || "Permission request";
    pushItem(
      "permission",
      "Permission",
      summary,
      details,
      "permission:" + (details.requestId || details.sessionId || "item-" + i)
    );
  }

  for (let i = 0; i < questions.length; i += 1) {
    const q = questions[i] && typeof questions[i] === "object" ? questions[i] : {};
    const details = notifRequestDetails(q, allCards, projectNames);
    let summary = notifString(q.question, q.text, q.description);
    if (!summary && Array.isArray(q.fields) && q.fields.length) {
      const field = q.fields[0] || {};
      summary = notifString(field.text, field.description, field.title);
    }
    if (!summary && Array.isArray(q.questions) && q.questions.length) {
      const first = q.questions[0] || {};
      summary = notifString(first.question, first.header);
    }
    if (!summary && q.title && notifString(q.title) !== "Questions") summary = notifString(q.title);
    if (!summary) summary = "Agent question";
    pushItem(
      "question",
      "Question",
      summary,
      details,
      "question:" + (details.requestId || details.sessionId || "item-" + i)
    );
  }

  for (let i = 0; i < reviewCards.length; i += 1) {
    const card = reviewCards[i] && typeof reviewCards[i] === "object" ? reviewCards[i] : {};
    const cardId = notifString(card.id, card.card_id);
    const cardTitle = notifString(card.title, card.name);
    const ticketKey = notifString(card.ticket_key, card.ticketKey, card.key);
    const projectId = notifString(card.project_id, card.projectId);
    const projectName = notifProjectName(projectId, card.project_name || card.projectName, projectNames);
    const sessionId = notifCardSessionIds(card)[0] || "";
    pushItem(
      "review",
      "Review",
      cardTitle || "Card waiting for review",
      { projectId, projectName, cardId, cardTitle, ticketKey, sessionId, requestId: "" },
      "review:" + (cardId || ticketKey || "item-" + i)
    );
  }

  return items;
}
// END notifications-pure

// Resolve the OpenCode session id behind a chat surface. The coordinator
// tracks its upstream OpenCode session id while loading the transcript; the
// session viewer shows the card session or a child/subagent session in its
// header, so that visible id is authoritative.
function openInOpenCodeSessionId(surface) {
  if (surface === "coordinator") {
    if (coordinatorUpstreamSessionId) return String(coordinatorUpstreamSessionId).trim();
    const active = (Array.isArray(coordinatorChatSessions) ? coordinatorChatSessions : [])
      .find((s) => s && String(s.id || "") === String(activeCoordinatorSessionId || ""));
    return String((active && active.session_id) || "").trim();
  }
  const headerEl = $("session-viewer-session-id");
  const headerId = headerEl ? String(headerEl.textContent || "").trim() : "";
  return headerId || String(currentSessionViewId() || "").trim();
}

// Prefer the card's ticket worktree (where the agent actually ran), then the
// owning project's checkout. The coordinator chat belongs to the selected
// project, so it uses that project's directory.
function openInOpenCodeDirectory(surface) {
  if (surface === "coordinator") {
    return projectDirectoryById[String(currentProjectId || "")] || "";
  }
  const card = currentCard;
  if (card && card.worktree_dir) return String(card.worktree_dir);
  const projectId = (card && card.project_id) || currentProjectId;
  return projectDirectoryById[String(projectId || "")] || "";
}

function closeOpenInOpenCodeMenus(except) {
  document.querySelectorAll("details.chat-shell-open-menu[open]").forEach((menu) => {
    if (menu !== except) menu.open = false;
  });
}

function openInOpenCodeStatusElement(menu) {
  if (!menu || typeof menu.querySelector !== "function") return null;
  return menu.querySelector("[data-open-in-opencode-status]");
}

function setOpenInOpenCodeMenuStatus(menu, text) {
  const el = openInOpenCodeStatusElement(menu);
  if (!el) return;
  el.textContent = text || "";
  el.hidden = !text;
}

function clearOpenInOpenCodeFeedback(menu) {
  if (!menu) return;
  if (menu.openInOpenCodeFeedbackTimer) {
    clearTimeout(menu.openInOpenCodeFeedbackTimer);
    menu.openInOpenCodeFeedbackTimer = null;
  }
  if (menu.openInOpenCodeFeedbackCleanup) {
    try { menu.openInOpenCodeFeedbackCleanup(); } catch (e) { /* ignore */ }
    menu.openInOpenCodeFeedbackCleanup = null;
  }
}

// A registered handler usually blurs the page (or hides it) as Desktop takes
// focus. If neither happens shortly after the anchor activation, assume the
// scheme is unregistered/Desktop is not connected and surface what to do.
function watchOpenInOpenCodeDesktopLaunch(menu, sessionId) {
  clearOpenInOpenCodeFeedback(menu);
  let settled = false;
  const settle = (state) => {
    if (settled) return;
    settled = true;
    clearOpenInOpenCodeFeedback(menu);
    const status = openInOpenCodeDesktopStatus(sessionId, state);
    setOpenInOpenCodeMenuStatus(menu, status);
    setMessage(status);
  };
  const onAway = () => settle("opened");
  const onVisibility = () => {
    if (document.hidden || document.visibilityState === "hidden") onAway();
  };
  window.addEventListener("blur", onAway);
  document.addEventListener("visibilitychange", onVisibility);
  menu.openInOpenCodeFeedbackCleanup = () => {
    window.removeEventListener("blur", onAway);
    document.removeEventListener("visibilitychange", onVisibility);
  };
  menu.openInOpenCodeFeedbackTimer = setTimeout(() => settle("failed"), 1500);
}

async function handleOpenInOpenCodeAction(menu, action) {
  const surface = (menu && menu.dataset.surface) || "session";
  const sessionId = openInOpenCodeSessionId(surface);
  if (!sessionId) {
    const status = openInOpenCodeDesktopStatus("", "missing");
    if (menu) {
      menu.open = true;
      setOpenInOpenCodeMenuStatus(menu, status);
    }
    setMessage(status);
    return;
  }
  if (action === "desktop") {
    // The desktop app handles x-scheme-handler/opencode; it can only resolve
    // the session when it is connected to the server that owns it.
    const launch = openInOpenCodeDesktopLaunch(sessionId);
    if (!launch.ok) {
      const status = openInOpenCodeDesktopStatus(sessionId, "failed");
      if (menu) {
        menu.open = true;
        setOpenInOpenCodeMenuStatus(menu, status);
      }
      setMessage(status);
      return;
    }
    // Keep the panel open so the launch feedback is visible in place.
    if (menu) menu.open = true;
    const opening = openInOpenCodeDesktopStatus(sessionId, "opening");
    if (menu) setOpenInOpenCodeMenuStatus(menu, opening);
    setMessage(opening);
    watchOpenInOpenCodeDesktopLaunch(menu, sessionId);
    return;
  }
  const text = action === "cli"
    ? openInOpenCodeCliCommand(sessionId, openInOpenCodeDirectory(surface))
    : sessionId;
  const copied = await copyChatText(text);
  setMessage(
    copied
      ? (action === "cli" ? "Copied OpenCode CLI command." : "Copied session ID.")
      : "Copy failed."
  );
}

function setupOpenInOpenCodeMenus() {
  document.querySelectorAll("[data-open-in-opencode]").forEach((menu) => {
    if (menu.openInOpenCodeBound) return;
    menu.openInOpenCodeBound = true;
    menu.addEventListener("toggle", () => {
      if (!menu.open) {
        clearOpenInOpenCodeFeedback(menu);
        return;
      }
      clearOpenInOpenCodeFeedback(menu);
      setOpenInOpenCodeMenuStatus(menu, "");
      closeOpenInOpenCodeMenus(menu);
    });
    menu.querySelectorAll("[data-open-in-opencode-action]").forEach((btn) => {
      btn.addEventListener("click", async (event) => {
        event.preventDefault();
        // Read the action by attribute name, not via dataset: the key derived
        // from `data-open-in-opencode-action` is `openInOpencodeAction`
        // (lowercase "c" in "opencode"), so a camel-cased OpenCode dataset
        // read was always undefined and every action fell through to copying
        // the bare session id.
        const action = btn.getAttribute("data-open-in-opencode-action") || "";
        // Desktop feedback lives in the panel, so leave it open for that
        // action; copy actions still close it immediately.
        if (action !== "desktop") menu.open = false;
        await handleOpenInOpenCodeAction(menu, action);
      });
    });
  });
  if (!setupOpenInOpenCodeMenus.documentBound) {
    setupOpenInOpenCodeMenus.documentBound = true;
    document.addEventListener("click", (event) => {
      const target = event.target;
      if (target && typeof target.closest === "function" && target.closest("[data-open-in-opencode]")) {
        return;
      }
      closeOpenInOpenCodeMenus(null);
    });
    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape") closeOpenInOpenCodeMenus(null);
    });
  }
}

function bindChatCopyButton(btn) {
  if (!btn || btn.chatCopyBound) return;
  // A JS property (not a data attribute) so re-parsed innerHTML copies are
  // re-bound, while nodes that kept their listener are not double-bound.
  btn.chatCopyBound = true;
  btn.addEventListener("click", async () => {
    const ok = await copyChatText(btn.dataset.copyText || "");
    btn.textContent = ok ? "Copied" : "Copy failed";
    btn.classList.toggle("is-copied", ok);
    setTimeout(() => {
      btn.textContent = "Copy";
      btn.classList.remove("is-copied");
    }, 1400);
  });
}

function chatCopyButton(text) {
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "chat-copy-btn";
  btn.title = "Copy message";
  btn.setAttribute("aria-label", "Copy message");
  btn.textContent = "Copy";
  btn.dataset.copyText = String(text == null ? "" : text);
  bindChatCopyButton(btn);
  return btn;
}

function chatMessageActions(messageId, surface) {
  const id = String(messageId == null ? "" : messageId).trim();
  if (!id) return null;
  // Child/standalone session views render another session's transcript:
  // never offer actions that would target the card's own session.
  if (surface === "session" && viewedSessionId) return null;
  const actions = document.createElement("div");
  actions.className = "chat-message-actions";
  const forkBtn = document.createElement("button");
  forkBtn.type = "button";
  forkBtn.className = "chat-fork-btn";
  forkBtn.textContent = "Fork";
  forkBtn.title = "Fork a new session from this message";
  forkBtn.addEventListener("click", () => forkChatMessage(surface, id));
  actions.appendChild(forkBtn);
  const revertBtn = document.createElement("button");
  revertBtn.type = "button";
  revertBtn.className = "chat-revert-btn";
  revertBtn.textContent = "Revert";
  revertBtn.title = "Revert the session to this message";
  revertBtn.addEventListener("click", () => revertChatMessage(surface, id));
  actions.appendChild(revertBtn);
  return actions;
}

async function forkChatMessage(surface, messageId) {
  const id = String(messageId == null ? "" : messageId).trim();
  if (!id) {
    setMessage("Cannot fork: missing message id.");
    return false;
  }
  if (
    !confirm(
      "Fork a new session from this message? The original session is kept."
    )
  ) {
    return false;
  }
  const payload = { message_id: id };
  try {
    if (surface === "coordinator") {
      if (!currentProjectId || isAllProjectsView) {
        setMessage("Select a project first.");
        return false;
      }
      const pid = currentProjectId;
      const localId = String(activeCoordinatorSessionId || "").trim();
      if (!localId) {
        setMessage("No active coordinator session to fork.");
        return false;
      }
      await fetchJson(
        `/api/projects/${pid}/coordinator-chat/sessions/${encodeURIComponent(localId)}/fork`,
        jsonOptions("POST", payload)
      );
      await loadCoordinatorChat(pid).catch(() => {});
      setMessage("Forked coordinator session from message.");
      return true;
    }
    const activeCard = activeSessionChatCard() || currentCard;
    if (!activeCard || !activeCard.id) {
      setMessage("Open a card session first.");
      return false;
    }
    const cardId = activeCard.id;
    const result = await fetchJson(
      `/api/cards/${cardId}/session-fork`,
      jsonOptions("POST", payload)
    );
    if (result && result.session_id) {
      activeCard.session_id = result.session_id;
      if (currentCard && String(currentCard.id) === String(cardId)) {
        currentCard.session_id = result.session_id;
      }
    }
    resetSessionViewNavigation();
    await loadSessionMessages(cardId).catch(() => {});
    setMessage("Forked card session from message.");
    return true;
  } catch (e) {
    setMessage("Failed to fork session from message: " + e.message);
    return false;
  }
}

async function revertChatMessage(surface, messageId) {
  const id = String(messageId == null ? "" : messageId).trim();
  if (!id) {
    setMessage("Cannot revert: missing message id.");
    return false;
  }
  if (
    !confirm(
      "Revert this session to this message? Later messages are rolled back."
    )
  ) {
    return false;
  }
  const payload = { message_id: id };
  try {
    if (surface === "coordinator") {
      if (!currentProjectId || isAllProjectsView) {
        setMessage("Select a project first.");
        return false;
      }
      const pid = currentProjectId;
      const localId = String(activeCoordinatorSessionId || "").trim();
      if (!localId) {
        setMessage("No active coordinator session to revert.");
        return false;
      }
      await fetchJson(
        `/api/projects/${pid}/coordinator-chat/sessions/${encodeURIComponent(localId)}/revert`,
        jsonOptions("POST", payload)
      );
      await loadCoordinatorChat(pid).catch(() => {});
      setMessage("Reverted coordinator session to message.");
      return true;
    }
    const activeCard = activeSessionChatCard() || currentCard;
    if (!activeCard || !activeCard.id) {
      setMessage("Open a card session first.");
      return false;
    }
    const cardId = activeCard.id;
    await fetchJson(
      `/api/cards/${cardId}/session-revert`,
      jsonOptions("POST", payload)
    );
    await loadSessionMessages(cardId).catch(() => {});
    setMessage("Reverted card session to message.");
    return true;
  } catch (e) {
    setMessage("Failed to revert session to message: " + e.message);
    return false;
  }
}

function decorateCodeBlocks(root) {
  if (!root || typeof root.querySelectorAll !== "function") return;
  for (const pre of Array.from(root.querySelectorAll("pre.sv-code"))) {
    // markdownCodeBlockHtml already puts a copy button in the block header,
    // which is a SIBLING of <pre>; guard on the whole block (not just inside
    // <pre>) or every fenced block ends up with two copy buttons.
    const block = (typeof pre.closest === "function" && pre.closest(".sv-code-block")) || pre;
    if (block.querySelector(".sv-code-copy, .sv-code-copy-btn")) continue;
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "sv-code-copy-btn";
    btn.title = "Copy code";
    btn.setAttribute("aria-label", "Copy code");
    btn.textContent = "Copy";
    btn.dataset.copyText = pre.textContent || "";
    bindChatCopyButton(btn);
    pre.appendChild(btn);
  }
}

// Re-bind copy affordances after the incremental renderer replaces a
// message's innerHTML (event listeners do not survive innerHTML copies).
function rebindChatCopy(root) {
  if (!root || typeof root.querySelectorAll !== "function") return;
  decorateCodeBlocks(root);
  root.querySelectorAll(".chat-copy-btn, .sv-code-copy-btn").forEach(bindChatCopyButton);
}

// Find-in-transcript: wraps matches in <mark class="chat-find-hit"> and
// tracks the current hit (is-current) for next/prev navigation. State is
// per transcript root so both chat surfaces search independently.
const chatFindState = new Map();

function chatFindSurfacePrefix(root) {
  return root && root.id === "coordinator-chat-messages" ? "coordinator-chat" : "session-viewer";
}

function updateChatFindCount(root, state) {
  const count = $(chatFindSurfacePrefix(root) + "-find-count");
  if (!count) return;
  if (!state || !state.query) { count.textContent = ""; return; }
  if (!state.hits.length) { count.textContent = "0/0"; return; }
  count.textContent = (state.index + 1) + "/" + state.hits.length;
}

function chatFindSnapshot(root) {
  const state = root ? chatFindState.get(root) : null;
  return state ? { query: state.query, index: state.index } : null;
}

function clearChatFind(root) {
  if (!root) return;
  const parents = new Set();
  for (const mark of Array.from(root.querySelectorAll("mark.chat-find-hit"))) {
    const parent = mark.parentNode;
    if (!parent) continue;
    parent.replaceChild(document.createTextNode(mark.textContent || ""), mark);
    parents.add(parent);
  }
  // Normalize once per parent (merges the text nodes restored above).
  parents.forEach((parent) => parent.normalize());
  chatFindState.delete(root);
  updateChatFindCount(root, null);
}

function setChatFindCurrent(root, index, scroll) {
  const state = chatFindState.get(root);
  if (!state || !state.hits.length) return;
  const total = state.hits.length;
  const previous = state.hits[state.index];
  if (previous) previous.classList.remove("is-current");
  state.index = ((index % total) + total) % total;
  const current = state.hits[state.index];
  if (current) current.classList.add("is-current");
  if (current && scroll !== false && current.scrollIntoView) {
    current.scrollIntoView({ block: "center", behavior: "smooth" });
  }
  updateChatFindCount(root, state);
}

function applyChatFind(root, query, options) {
  if (!root) return [];
  clearChatFind(root);
  const needle = String(query == null ? "" : query).trim();
  if (!needle) return [];
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
    acceptNode(node) {
      if (!node.nodeValue || !node.nodeValue.trim()) return NodeFilter.FILTER_REJECT;
      const parent = node.parentElement;
      if (!parent) return NodeFilter.FILTER_REJECT;
      if (parent.closest("script, style, button, input, textarea, select, mark.chat-find-hit")) {
        return NodeFilter.FILTER_REJECT;
      }
      return NodeFilter.FILTER_ACCEPT;
    },
  });
  const nodes = [];
  while (walker.nextNode()) nodes.push(walker.currentNode);
  const needleLower = needle.toLowerCase();
  const hits = [];
  for (const node of nodes) {
    const value = node.nodeValue || "";
    const lower = value.toLowerCase();
    let index = lower.indexOf(needleLower);
    if (index < 0) continue;
    const frag = document.createDocumentFragment();
    let last = 0;
    while (index >= 0) {
      if (index > last) frag.appendChild(document.createTextNode(value.slice(last, index)));
      const mark = document.createElement("mark");
      mark.className = "chat-find-hit";
      mark.textContent = value.slice(index, index + needle.length);
      frag.appendChild(mark);
      hits.push(mark);
      last = index + needle.length;
      index = lower.indexOf(needleLower, last);
    }
    if (last < value.length) frag.appendChild(document.createTextNode(value.slice(last)));
    if (node.parentNode) node.parentNode.replaceChild(frag, node);
  }
  const state = { query: needle, hits, index: 0 };
  chatFindState.set(root, state);
  if (hits.length && !(options && options.silent)) setChatFindCurrent(root, 0);
  else updateChatFindCount(root, state);
  return hits;
}

function restoreChatFind(root, snapshot) {
  if (!snapshot || !snapshot.query) return;
  const hits = applyChatFind(root, snapshot.query, { silent: true });
  if (hits.length) {
    setChatFindCurrent(root, Math.min(snapshot.index, hits.length - 1), false);
  }
}

function chatFindNext(root) {
  const state = chatFindState.get(root);
  if (state && state.hits.length) setChatFindCurrent(root, state.index + 1);
}

function chatFindPrev(root) {
  const state = chatFindState.get(root);
  if (state && state.hits.length) setChatFindCurrent(root, state.index - 1);
}

function bindChatFind(rootId, prefix) {
  const root = $(rootId);
  const input = $(prefix + "-find-input");
  if (!root || !input) return;
  input.addEventListener("input", () => applyChatFind(root, input.value));
  input.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      if (event.shiftKey) chatFindPrev(root); else chatFindNext(root);
    } else if (event.key === "Escape") {
      event.preventDefault();
      input.value = "";
      clearChatFind(root);
    }
  });
  const prev = $(prefix + "-find-prev");
  if (prev) prev.addEventListener("click", () => chatFindPrev(root));
  const next = $(prefix + "-find-next");
  if (next) next.addEventListener("click", () => chatFindNext(root));
}

// Enter sends, Shift+Enter inserts a newline (chat parity 5/6). Bound
// once per textarea; `onSend` is invoked directly (no form submit race).
// `onMenuKey` (slash/@-mention menus) gets first refusal of every key:
// when it consumes the event (arrows/Enter/Escape on an open menu) the
// send path never sees it.
function bindChatComposerKeys(inputEl, onSend, onMenuKey, surface) {
  if (!inputEl || inputEl.dataset.chatKeysBound) return;
  inputEl.dataset.chatKeysBound = "1";
  inputEl.addEventListener("keydown", (event) => {
    if (onMenuKey && onMenuKey(event)) return;
    if (surface && handleChatComposerHistoryKeydown(surface, event)) return;
    if (surface && handleChatComposerAgentCycle(surface, event)) return;
    if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
      event.preventDefault();
      onSend();
    }
  });
}

// ------------------------------------------------------------------
// WebUI composer parity: slash-command menu, @-mention menu, file
// drag-and-drop, visible send queue and edit/retry — shared by the
// coordinator composer and the card-session composer.
// ------------------------------------------------------------------

// Built-ins the board executes itself (mirrors the upstream WebUI
// palette actions); custom commands come from the server, which merges
// them with upstream's `GET /api/command` list.
const CHAT_BUILTIN_SLASH_COMMANDS = [
  { name: "compact", description: "Summarize the session to reduce context size", builtin: true },
  { name: "undo", description: "Undo the last message", builtin: true },
  { name: "redo", description: "Redo the last undone message", builtin: true },
  { name: "help", description: "Explain the available slash commands", builtin: true },
];
let chatSlashCommands = CHAT_BUILTIN_SLASH_COMMANDS.slice();
let chatSlashCommandsLoaded = false;

async function loadChatSlashCommands() {
  if (chatSlashCommandsLoaded) return chatSlashCommands;
  try {
    const data = await fetchJson("/api/opencode/commands");
    const list = asArray(data, ["commands"]);
    if (list.length > 0) chatSlashCommands = list;
  } catch (e) { /* built-ins still work offline */ }
  chatSlashCommandsLoaded = true;
  return chatSlashCommands;
}

function parseChatSlashCommand(text) {
  const m = String(text || "").trim().match(/^\/([A-Za-z0-9_-]+)(?:\s+([\s\S]*))?$/);
  if (!m) return null;
  return { name: m[1], text: (m[2] || "").trim() };
}

// BEGIN chat-composer-aria-pure
// DOM-free combobox/listbox ARIA helpers shared by the coordinator and
// session composer slash/@ menus; extracted and executed by
// tests/chat_parity_audit.rs.
function chatComposerOptionId(menuId, index) {
  return String(menuId) + "-option-" + String(index);
}

function chatComposerAriaState(menuId, itemCount, activeIndex, open) {
  var count = Number(itemCount);
  if (!isFinite(count) || count < 0) count = 0;
  count = Math.floor(count);
  var optionIds = [];
  for (var i = 0; i < count; i += 1) {
    optionIds.push(chatComposerOptionId(menuId, i));
  }
  var expanded = !!open && count > 0;
  var activeDescendant = "";
  if (expanded) {
    var raw = Number(activeIndex);
    if (!isFinite(raw)) raw = 0;
    raw = raw < 0 ? Math.ceil(raw) : Math.floor(raw);
    var wrapped = ((raw % count) + count) % count;
    activeDescendant = chatComposerOptionId(menuId, wrapped);
  }
  return { expanded: expanded, activeDescendant: activeDescendant, optionIds: optionIds };
}
// END chat-composer-aria-pure

// BEGIN chat-terminal-slash-pure
// DOM-free slash-command helpers shared by the coordinator and session
// composers; extracted and executed by tests/chat_terminal_ui_parity.rs.
function chatSlashFilterCommands(commands, query) {
  var list = Array.isArray(commands) ? commands : [];
  var q = String(query == null ? "" : query).trim();
  if (q.charAt(0) === "/") q = q.slice(1);
  q = q.trim().toLowerCase();
  if (!q) return list.slice();
  var ranked = [];
  for (var i = 0; i < list.length; i += 1) {
    var cmd = list[i] || {};
    var name = String(cmd.name || "").toLowerCase();
    var desc = String(cmd.description || "").toLowerCase();
    var rank = -1;
    if (name.indexOf(q) === 0) rank = 0;
    else if (name.indexOf(q) >= 0) rank = 1;
    else if (desc.indexOf(q) >= 0) rank = 2;
    if (rank >= 0) ranked.push({ rank: rank, index: i, command: cmd });
  }
  ranked.sort(function (a, b) {
    if (a.rank !== b.rank) return a.rank - b.rank;
    return a.index - b.index;
  });
  var out = [];
  for (var j = 0; j < ranked.length; j += 1) out.push(ranked[j].command);
  return out;
}

function chatSlashTokenAt(value, caret) {
  var text = String(value == null ? "" : value);
  var pos = typeof caret === "number" && isFinite(caret) ? Math.floor(caret) : text.length;
  if (pos < 0) pos = 0;
  if (pos > text.length) pos = text.length;
  var before = text.slice(0, pos);
  var m = before.match(/^\/([A-Za-z0-9_-]*)$/);
  if (!m) return null;
  return { query: m[1] };
}

function chatSlashEnterActsAsExecute(menuKind, itemName, value, caret) {
  if (menuKind !== "slash") return false;
  var token = chatSlashTokenAt(value, caret);
  if (!token || !token.query) return false;
  var name = String(itemName == null ? "" : itemName).trim();
  if (name.charAt(0) === "/") name = name.slice(1);
  if (!name) return false;
  return token.query.toLowerCase() === name.toLowerCase();
}

function chatSlashResolveCommand(commands, name) {
  var list = Array.isArray(commands) ? commands : [];
  var raw = String(name == null ? "" : name).trim();
  if (raw.charAt(0) === "/") raw = raw.slice(1);
  raw = raw.trim().toLowerCase();
  if (!raw) return null;
  for (var i = 0; i < list.length; i += 1) {
    var cmd = list[i];
    if (cmd && String(cmd.name || "").toLowerCase() === raw) return cmd;
  }
  return null;
}

function chatSlashCommandTarget(surface, projectId, cardId, viewedSessionId) {
  if (surface === "session") {
    if (viewedSessionId) {
      return {
        ok: false,
        error: "Slash commands run on the card session — go back to the session first.",
      };
    }
    var id = String(cardId == null ? "" : cardId).trim();
    if (!id) {
      return { ok: false, error: "No active session card for this chat tab." };
    }
    return { ok: true, url: "/api/cards/" + encodeURIComponent(id) + "/session-command" };
  }
  if (surface === "coordinator") {
    var pid = String(projectId == null ? "" : projectId).trim();
    if (!pid) {
      return { ok: false, error: "Select a project before running a coordinator slash command." };
    }
    return { ok: true, url: "/api/projects/" + encodeURIComponent(pid) + "/coordinator-command" };
  }
  return { ok: false, error: "Unknown chat surface for slash commands." };
}
// END chat-terminal-slash-pure

// BEGIN chat-shell-mode-pure
// DOM-free chat shell-mode (`!command`) parser/state helpers shared by the
// coordinator and card-session composers; extracted and executed standalone
// by tests/chat_shell_mode_ui.rs.
function chatShellModeParse(text) {
  var value = text == null ? "" : String(text);
  var trimmed = value.replace(/^\s+/, "");
  if (trimmed.charAt(0) === "!") {
    return { shell: true, command: trimmed.slice(1).trim() };
  }
  return { shell: false, command: "" };
}

function chatShellModeEscape(text) {
  var parsed = chatShellModeParse(text);
  if (parsed.shell) return "";
  return text == null ? "" : String(text);
}

function chatShellModeStripBang(text) {
  var parsed = chatShellModeParse(text);
  if (parsed.shell) return parsed.command;
  return text == null ? "" : String(text);
}

function chatShellModeState(text, options) {
  var opts = options || {};
  var readOnly = !!opts.readOnly;
  var parsed = chatShellModeParse(text);
  if (readOnly) {
    return {
      shell: false,
      command: "",
      label: "Shell",
      hint: "Read-only session — messaging and shell mode are disabled",
      slashMenuEnabled: false,
      mentionMenuEnabled: false,
      historyEnabled: false,
      canExecute: false,
      readOnly: true,
    };
  }
  if (parsed.shell) {
    return {
      shell: true,
      command: parsed.command,
      label: "Shell",
      hint: "Shell mode · Enter to run · Shift+Enter for a new line",
      slashMenuEnabled: false,
      mentionMenuEnabled: false,
      historyEnabled: false,
      canExecute: parsed.command.length > 0,
      readOnly: false,
    };
  }
  return {
    shell: false,
    command: "",
    label: "Shell",
    hint: "Enter to send · Shift+Enter for a new line",
    slashMenuEnabled: true,
    mentionMenuEnabled: true,
    historyEnabled: true,
    canExecute: false,
    readOnly: false,
  };
}

function chatShellModeTabStateInit() {
  return { entries: {} };
}

function chatShellModeTabStateSet(state, key, text) {
  if (!state) return;
  if (!state.entries) state.entries = {};
  state.entries[String(key == null ? "" : key)] = text == null ? "" : String(text);
}

function chatShellModeTabStateGet(state, key) {
  var entry = state && state.entries ? state.entries[String(key == null ? "" : key)] : "";
  return chatShellModeState(typeof entry === "string" ? entry : "");
}

function chatShellModeTabStateClear(state, key) {
  if (!state || !state.entries) return;
  delete state.entries[String(key == null ? "" : key)];
}
// END chat-shell-mode-pure

// Runtime chat shell-mode (`!command`) state/UI shared by both surfaces.
const chatShellModeTabs = chatShellModeTabStateInit();

function chatShellModeElements(surface) {
  if (surface === "session") {
    return {
      input: $("session-chat-input"),
      form: $("session-chat-form"),
      label: $("session-chat-shell-mode"),
      hint: $("session-chat-hint"),
    };
  }
  return {
    input: $("coordinator-chat-input"),
    form: $("coordinator-chat-form"),
    label: $("coordinator-chat-shell-mode"),
    hint: $("coordinator-chat-hint"),
  };
}

function chatShellModeTabKey(surface) {
  if (surface === "coordinator") return "coordinator";
  const tab = typeof activeSessionChatTab === "function" ? activeSessionChatTab() : null;
  if (tab && tab.id) return String(tab.id);
  const activeCard =
    (typeof activeSessionChatCard === "function" ? activeSessionChatCard() : null) ||
    currentCard;
  if (activeCard && activeCard.id) return "card:" + String(activeCard.id);
  if (viewedSessionId) return "session:" + String(viewedSessionId);
  return "session";
}

// Child/reviewer session views are read-only: shell mode is disabled there.
function chatShellModeReadOnly(surface) {
  return surface === "session" && !!viewedSessionId;
}

function chatShellModeStateFor(surface, text) {
  const input = chatComposerInputEl(surface);
  const value =
    text !== undefined
      ? String(text == null ? "" : text)
      : input
        ? String(input.value || "")
        : "";
  return chatShellModeState(value, { readOnly: chatShellModeReadOnly(surface) });
}

function applyChatShellModeAttrs(el, active) {
  if (!el) return;
  const value = active ? "true" : "false";
  if (typeof el.setAttribute === "function") el.setAttribute("data-shell-mode", value);
  if (el.dataset) el.dataset.shellMode = value;
  if (el.classList) el.classList.toggle("is-shell-mode", active);
}

function applyChatShellModeUi(surface, text) {
  const els = chatShellModeElements(surface);
  const value =
    text !== undefined
      ? String(text == null ? "" : text)
      : els.input
        ? String(els.input.value || "")
        : "";
  const state = chatShellModeStateFor(surface, value);
  const active = !!state.shell;
  applyChatShellModeAttrs(els.input, active);
  applyChatShellModeAttrs(els.form, active);
  if (els.label) {
    els.label.hidden = !active;
    els.label.textContent = "Shell";
  }
  // Close any open composer menu (which resets the hint) before applying the
  // shell-mode hint so the hint is never clobbered back to the chat default.
  if (active) hideChatComposerMenu(surface);
  if (els.hint) els.hint.textContent = state.hint;
  const key = chatShellModeTabKey(surface);
  if (state.readOnly) chatShellModeTabStateClear(chatShellModeTabs, key);
  else chatShellModeTabStateSet(chatShellModeTabs, key, value);
  return state;
}

function handleChatShellModeEscape(surface, event) {
  if (!event || event.key !== "Escape") return false;
  const input = chatComposerInputEl(surface);
  if (!input) return false;
  if (!chatShellModeStateFor(surface, input.value).shell) return false;
  if (typeof event.preventDefault === "function") event.preventDefault();
  input.value = chatShellModeEscape(input.value);
  if (surface === "session") saveSessionDraft();
  else saveCoordinatorDraft();
  hideChatComposerMenu(surface);
  if (typeof input.focus === "function") input.focus();
  return true;
}

// Keep a transcript container's cached innerHTML in sync with its patched
// children for shell-result rendering (browsers already reflect children in
// innerHTML, so this is a no-op there).
function syncChatTranscriptInnerHtml(container) {
  if (!container) return;
  if (String(container.innerHTML || "")) return;
  const children = container.children ? Array.from(container.children) : [];
  if (children.length === 0) return;
  const html = children
    .map((child) => (child && child.outerHTML) || "")
    .join("");
  if (html) container.innerHTML = html;
}

function appendChatShellInlineResult(surface, command, result) {
  const res = result || {};
  const status = String(res.status || res.shell_status || "error");
  const errorText = res.error
    ? String(res.error)
    : status === "timeout"
      ? "Shell command timed out"
      : status === "killed"
        ? "Shell command was killed"
        : status === "ok"
          ? ""
          : "Shell command failed";
  const html = sessionShellMessageHtml(
    {
      type: "shell",
      command: command,
      output: res.output != null ? String(res.output) : "",
      exit_code: res.exit_code !== undefined ? res.exit_code : res.exit,
      status: status,
      shell_status: res.shell_status || status,
      error: errorText,
    },
    ""
  );
  const container = $(
    surface === "session" ? "session-viewer-body" : "coordinator-chat-messages"
  );
  if (container) {
    const holder = document.createElement("div");
    holder.innerHTML = html;
    const node = holder.firstElementChild || holder;
    if (node) container.appendChild(node);
    syncChatTranscriptInnerHtml(container);
  }
  if (errorText) setChatError(surface, errorText);
  return html;
}

async function executeChatShellCommand(surface, command) {
  const cmd = String(command == null ? "" : command).trim();
  if (!cmd) return false;
  let url = "";
  let cardId = "";
  let projectId = "";
  if (surface === "session") {
    const card = activeSessionChatCard() || currentCard;
    if (!card || !card.id) {
      setMessage("No card session to run shell commands in.");
      return false;
    }
    if (chatShellModeReadOnly("session")) {
      setMessage("Go back to the card session before running shell commands.");
      return false;
    }
    cardId = String(card.id);
    url = `/api/cards/${cardId}/session-shell`;
  } else {
    if (!currentProjectId || isAllProjectsView) {
      setMessage(
        "Select a project first (Coordinator Chat is per-project, not available in the All projects view)."
      );
      return false;
    }
    projectId = String(currentProjectId);
    url = `/api/projects/${projectId}/coordinator-chat/shell`;
  }
  const els = chatShellModeElements(surface);
  if (els.input) els.input.value = "";
  hideChatComposerMenu(surface);
  if (surface === "session") {
    pendingSessionAttachments = [];
    renderSessionAttachmentChips();
    clearChatDraft(sessionDraftKey(cardId));
    saveSessionDraft();
  } else {
    pendingChatAttachments = [];
    renderChatAttachmentChips();
    saveCoordinatorDraft();
  }
  applyChatShellModeUi(surface);
  if (els.input && typeof els.input.focus === "function") els.input.focus();
  try {
    const result = await fetchJson(url, jsonOptions("POST", { command: cmd }));
    const status = result && result.status ? String(result.status).toLowerCase() : "";
    if (status !== "ok") {
      appendChatShellInlineResult(
        surface,
        cmd,
        result || { status: "error", error: "Shell command failed" }
      );
      return false;
    }
    if (surface === "session") {
      const bodyEl = $("session-viewer-body");
      await loadSessionMessages(cardId, {
        onRendered: () => syncChatTranscriptInnerHtml(bodyEl || $("session-viewer-body")),
      }).catch(() => {
        syncChatTranscriptInnerHtml(bodyEl || $("session-viewer-body"));
      });
      const currentBody = $("session-viewer-body");
      syncChatTranscriptInnerHtml(currentBody);
      if (currentBody && chatShellNearBottom(currentBody)) chatShellScrollToBottom(currentBody);
    } else {
      await loadCoordinatorChat(projectId).catch(() => {});
    }
    return true;
  } catch (e) {
    const message = e && e.message ? e.message : String(e || "Shell command failed");
    appendChatShellInlineResult(surface, cmd, {
      status: "error",
      exit_code: null,
      output: "",
      error: message,
    });
    return false;
  }
}

// BEGIN chat-command-palette-pure
// DOM-free catalog, filtering, grouping, navigation and ARIA state for the
// board chat command palette (OpenCode TUI Ctrl+P parity). Extracted and
// executed by tests/chat_terminal_palette.rs under node/gjs; keep it
// self-contained (no DOM, no app.js globals).
function chatPaletteActionsForSurface(surface) {
  const isSession = surface === "session";
  const navigation = [
    {
      id: "switch-chat-tab",
      label: "Switch chat tab",
      group: "Navigation",
      shortcut: "",
      keywords: "tab next previous",
    },
  ];
  if (!isSession) {
    navigation.push({
      id: "switch-coordinator-session",
      label: "Switch coordinator session",
      group: "Navigation",
      shortcut: "",
      keywords: "conversation archive",
    });
  }
  navigation.push(
    { id: "refresh", label: "Refresh", group: "Navigation", shortcut: "", keywords: "reload" },
    { id: "jump-latest", label: "Jump to latest", group: "Navigation", shortcut: "End", keywords: "bottom scroll" },
    { id: "help", label: "Help", group: "Navigation", shortcut: "/help", keywords: "commands manual" }
  );
  const model = [
    { id: "switch-agent", label: "Switch agent", group: "Model & agent", shortcut: "", keywords: "agent" },
    { id: "switch-model", label: "Switch model", group: "Model & agent", shortcut: "", keywords: "provider variant" },
  ];
  const board = [
    { id: "project-settings", label: "Project settings", group: "Board", shortcut: "", keywords: "config landing ticket start review" },
  ];
  if (isSession) {
    board.push({
      id: "card-diff",
      label: "Open card diff",
      group: "Board",
      shortcut: "",
      keywords: "changes patch",
    });
  }
  const session = [
    { id: "new-session", label: "New session", group: "Session", shortcut: "", keywords: "clear start fresh" },
    { id: "compact", label: "Compact conversation", group: "Session", shortcut: "/compact", keywords: "summarize context" },
    { id: "undo", label: "Undo last message", group: "Session", shortcut: "/undo", keywords: "revert" },
    { id: "redo", label: "Redo last message", group: "Session", shortcut: "/redo", keywords: "restore" },
    {
      id: "shell-mode",
      label: "Shell mode (!command)",
      group: "Session",
      shortcut: "",
      keywords: "shell command terminal",
    },
    { id: "copy-session-id", label: "Copy session ID", group: "Session", shortcut: "", keywords: "clipboard" },
    { id: "open-in-opencode", label: "Open in OpenCode", group: "Session", shortcut: "", keywords: "desktop cli" },
  ];
  if (isSession) {
    session.push({
      id: "session-info",
      label: "Session info",
      group: "Session",
      shortcut: "",
      keywords: "metadata details",
    });
  }
  const tui = [
    {
      id: "tui-theme",
      label: "Change TUI theme",
      group: "TUI",
      shortcut: "",
      keywords: "theme colour color",
      unsupported: true,
      reason: "TUI-only action: OpenCode TUI themes do not apply in the board's embedded web UI.",
    },
  ];
  return navigation.concat(model, board, session, tui);
}

function chatPaletteFilterActions(actions, query) {
  const list = Array.isArray(actions) ? actions : [];
  const normalized = String(query == null ? "" : query).trim().toLowerCase();
  if (!normalized) return list.slice();
  const terms = normalized.split(" ").filter(Boolean);
  return list.filter((action) => {
    if (!action) return false;
    const haystack = [action.id, action.label, action.group, action.keywords]
      .filter(Boolean)
      .join(" ")
      .toLowerCase();
    return terms.every((term) => haystack.indexOf(term) >= 0);
  });
}

function chatPaletteGroupActions(actions) {
  const list = Array.isArray(actions) ? actions : [];
  const groups = [];
  const indexByGroup = {};
  for (let i = 0; i < list.length; i += 1) {
    const action = list[i];
    if (!action) continue;
    const label = String(action.group || "Actions");
    if (!Object.prototype.hasOwnProperty.call(indexByGroup, label)) {
      indexByGroup[label] = groups.length;
      groups.push({ group: label, items: [] });
    }
    groups[indexByGroup[label]].items.push(action);
  }
  return groups;
}

function chatPaletteNavigate(index, key, count, pageSize) {
  const total = Number(count);
  if (!isFinite(total) || total <= 0) return -1;
  const size = Math.floor(total);
  if (size <= 0) return -1;
  let page = Number(pageSize);
  if (!isFinite(page) || page < 1) page = 8;
  page = Math.floor(page);
  const raw = Number(index);
  const current = isFinite(raw) ? Math.floor(raw) : -1;
  if (key === "ArrowDown") {
    if (current < 0) return 0;
    return (Math.min(current, size - 1) + 1) % size;
  }
  if (key === "ArrowUp") {
    if (current < 0) return size - 1;
    const clamped = Math.min(current, size - 1);
    return (clamped - 1 + size) % size;
  }
  if (key === "Home") return 0;
  if (key === "End") return size - 1;
  if (key === "PageDown") {
    const base = current < 0 ? 0 : Math.min(current, size - 1);
    return Math.min(size - 1, base + page);
  }
  if (key === "PageUp") {
    const base = current < 0 ? size - 1 : Math.min(current, size - 1);
    return Math.max(0, base - page);
  }
  return current;
}

function chatPaletteAriaState(listId, count, activeIndex, open) {
  const id = String(listId == null ? "" : listId);
  let total = Number(count);
  if (!isFinite(total) || total < 0) total = 0;
  total = Math.floor(total);
  const optionIds = [];
  for (let i = 0; i < total; i += 1) optionIds.push(id + "-option-" + i);
  const expanded = !!open && total > 0;
  let activeDescendant = "";
  if (expanded) {
    let raw = Number(activeIndex);
    if (!isFinite(raw)) raw = 0;
    raw = raw < 0 ? Math.ceil(raw) : Math.floor(raw);
    const wrapped = ((raw % total) + total) % total;
    activeDescendant = id + "-option-" + wrapped;
  }
  return { expanded: expanded, activeDescendant: activeDescendant, optionIds: optionIds };
}
// END chat-command-palette-pure

// BEGIN chat-prompt-history-pure
// DOM-free prompt-history scoping/navigation and primary-agent cycling
// helpers shared by the coordinator and card-session composers. Extracted
// and executed by tests/chat_terminal_keyboard_ui.rs under node/gjs; keep
// this block self-contained (no DOM, no app.js globals).
function chatPromptHistoryKey(scope) {
  if (!scope || typeof scope !== "object") return null;
  const surface = String(scope.surface || "");
  if (surface === "coordinator") {
    const projectId = String(scope.projectId || "");
    if (!projectId) return null;
    const sessionId = scope.coordinatorSessionId ? String(scope.coordinatorSessionId) : "";
    return sessionId
      ? "coordinator:" + projectId + ":" + sessionId
      : "coordinator:" + projectId;
  }
  if (surface === "session") {
    const cardId = String(scope.cardId || "");
    if (!cardId) return null;
    return "session:" + cardId;
  }
  return null;
}

function chatPromptHistoryPush(history, key, prompt, limit) {
  const source = history && typeof history === "object" ? history : {};
  const next = {};
  Object.keys(source).forEach((name) => {
    next[name] = Array.isArray(source[name]) ? source[name].slice() : [];
  });
  const text = typeof prompt === "string" ? prompt : String(prompt == null ? "" : prompt);
  if (!key || !text.trim()) return next;
  const cap =
    typeof limit === "number" && isFinite(limit) && limit > 0 ? Math.floor(limit) : 50;
  const entries = Array.isArray(next[key]) ? next[key].slice() : [];
  if (entries.length && entries[entries.length - 1] === text) {
    next[key] = entries;
    return next;
  }
  entries.push(text);
  while (entries.length > cap) entries.shift();
  next[key] = entries;
  return next;
}

function chatPromptHistoryStep(state, key, entries, action, currentValue) {
  const source = state && typeof state === "object" ? state : {};
  const base = {
    activeKey: typeof source.activeKey === "string" ? source.activeKey : "",
    browsing: !!source.browsing,
    index:
      typeof source.index === "number" && isFinite(source.index)
        ? Math.floor(source.index)
        : 0,
    draft: typeof source.draft === "string" ? source.draft : "",
  };
  const value =
    typeof currentValue === "string"
      ? currentValue
      : (currentValue == null ? "" : String(currentValue));
  const scope = typeof key === "string" ? key : "";
  const list = Array.isArray(entries) ? entries : [];
  const copyState = () => ({
    activeKey: base.activeKey,
    browsing: base.browsing,
    index: base.index,
    draft: base.draft,
  });
  if (action === "ArrowUp") {
    if (!scope || list.length === 0) {
      return { state: copyState(), value, handled: false };
    }
    const browsingSame = base.browsing && base.activeKey === scope;
    if (!browsingSame) {
      // Never hijack a non-empty composer: only an empty composer starts
      // history browsing, regardless of any previously recorded activeKey.
      if (value !== "") {
        return { state: copyState(), value, handled: false };
      }
      const next = {
        activeKey: scope,
        browsing: true,
        index: list.length - 1,
        // Preserve a previously stashed draft only when no scope has been
        // recorded yet (the composer was cleared after a non-hijacked
        // ArrowUp); never carry a draft over from a different scope.
        draft: !base.activeKey ? base.draft : "",
      };
      return { state: next, value: String(list[next.index]), handled: true };
    }
    const nextIndex = Math.max(0, Math.min(list.length - 1, base.index - 1));
    return {
      state: {
        activeKey: scope,
        browsing: true,
        index: nextIndex,
        draft: base.draft,
      },
      value: String(list[nextIndex]),
      handled: true,
    };
  }
  if (action === "ArrowDown") {
    if (!base.browsing || base.activeKey !== scope) {
      return { state: copyState(), value, handled: false };
    }
    if (list.length === 0) {
      const exited = copyState();
      exited.browsing = false;
      exited.index = 0;
      return { state: exited, value: base.draft, handled: true };
    }
    if (base.index < list.length - 1) {
      const nextIndex = base.index + 1;
      return {
        state: {
          activeKey: scope,
          browsing: true,
          index: nextIndex,
          draft: base.draft,
        },
        value: String(list[nextIndex]),
        handled: true,
      };
    }
    return {
      state: { activeKey: scope, browsing: false, index: 0, draft: base.draft },
      value: base.draft,
      handled: true,
    };
  }
  if (action === "Escape") {
    if (!base.browsing || base.activeKey !== scope) {
      return { state: copyState(), value, handled: false };
    }
    return {
      state: { activeKey: scope, browsing: false, index: 0, draft: base.draft },
      value: base.draft,
      handled: true,
    };
  }
  return { state: copyState(), value, handled: false };
}

function chatAgentCycleOptions(options, currentValue, direction) {
  const source = Array.isArray(options) ? options : [];
  const values = [];
  source.forEach((option) => {
    if (!option) return;
    if (option.disabled) return;
    if (
      option.enabled === false ||
      (typeof option.enabled === "string" &&
        option.enabled.trim().toLowerCase() === "false")
    ) {
      return;
    }
    const mode = String(option.mode || "").trim().toLowerCase();
    if (mode === "subagent") return;
    const value = String(option.value || "");
    if (!value) return;
    values.push(value);
  });
  if (values.length === 0) return null;
  const step = Number(direction) < 0 ? -1 : 1;
  const current = String(currentValue == null ? "" : currentValue);
  const index = values.indexOf(current);
  if (index < 0) return step > 0 ? values[0] : values[values.length - 1];
  const nextIndex = (index + step + values.length) % values.length;
  return values[nextIndex];
}
// END chat-prompt-history-pure

const CHAT_PROMPT_HISTORY_STORAGE_KEY = "opencode-board-chat-history";
const CHAT_PROMPT_HISTORY_LIMIT = 50;
let chatPromptHistory = {};
const chatPromptHistoryState = {
  coordinator: { activeKey: "", browsing: false, index: 0, draft: "" },
  session: { activeKey: "", browsing: false, index: 0, draft: "" },
};

function loadChatPromptHistoryFromStorage() {
  try {
    const raw = localStorage.getItem(CHAT_PROMPT_HISTORY_STORAGE_KEY);
    if (!raw) return;
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return;
    Object.keys(parsed).forEach((key) => {
      if (!key || !Array.isArray(parsed[key])) return;
      const entries = parsed[key]
        .filter((entry) => typeof entry === "string" && entry.trim() !== "")
        .slice(-CHAT_PROMPT_HISTORY_LIMIT);
      if (entries.length > 0) chatPromptHistory[key] = entries;
    });
  } catch (e) { /* storage unavailable or corrupted: in-memory history only */ }
}

function saveChatPromptHistory() {
  try {
    localStorage.setItem(
      CHAT_PROMPT_HISTORY_STORAGE_KEY,
      JSON.stringify(chatPromptHistory)
    );
  } catch (e) { /* storage unavailable: in-memory history only */ }
}

function chatComposerHistoryScope(surface) {
  if (surface === "session") {
    const cardId =
      activeSessionChatCardId() ||
      (currentCard && currentCard.id) ||
      lastSessionCardId ||
      "";
    return chatPromptHistoryKey({ surface: "session", cardId: cardId });
  }
  return chatPromptHistoryKey({
    surface: "coordinator",
    projectId: currentProjectId || "",
    coordinatorSessionId: activeCoordinatorSessionId || "",
  });
}

function recordChatPromptHistory(key, text) {
  if (!key) return;
  const trimmed = typeof text === "string" ? text : String(text == null ? "" : text);
  if (!trimmed.trim()) return;
  chatPromptHistory = chatPromptHistoryPush(
    chatPromptHistory,
    key,
    trimmed,
    CHAT_PROMPT_HISTORY_LIMIT
  );
  saveChatPromptHistory();
}

function resetChatPromptHistoryState(surface) {
  const blank = () => ({ activeKey: "", browsing: false, index: 0, draft: "" });
  if (surface && chatPromptHistoryState[surface]) {
    chatPromptHistoryState[surface] = blank();
    return;
  }
  chatPromptHistoryState.coordinator = blank();
  chatPromptHistoryState.session = blank();
}

function handleChatComposerHistoryKeydown(surface, event) {
  if (!event || event.isComposing) return false;
  if (chatCommandPaletteState.open) return false;
  if (!chatShellModeStateFor(surface).historyEnabled) return false;
  const menu = chatComposerMenus[surface];
  const menuEl = chatComposerMenuEl(surface);
  const menuOpen =
    !!menuEl &&
    !menuEl.hidden &&
    !!menu &&
    Array.isArray(menu.items) &&
    menu.items.length > 0;
  if (menuOpen) return false;
  const key = event.key;
  if (key !== "ArrowUp" && key !== "ArrowDown" && key !== "Escape") return false;
  if (
    (key === "ArrowUp" || key === "ArrowDown") &&
    (event.shiftKey || event.altKey || event.ctrlKey || event.metaKey)
  ) {
    return false;
  }
  const input = chatComposerInputEl(surface);
  if (!input) return false;
  const scopeKey = chatComposerHistoryScope(surface);
  if (!scopeKey) return false;
  const entries = Array.isArray(chatPromptHistory[scopeKey])
    ? chatPromptHistory[scopeKey]
    : [];
  const state =
    chatPromptHistoryState[surface] ||
    { activeKey: "", browsing: false, index: 0, draft: "" };
  const result = chatPromptHistoryStep(state, scopeKey, entries, key, input.value);
  if (
    surface === "coordinator" &&
    key === "ArrowUp" &&
    !result.handled &&
    !state.browsing &&
    input.value !== ""
  ) {
    // A non-empty coordinator composer is never hijacked, but remember its
    // unsent draft so a later history walk after manually clearing the
    // composer can still restore it.
    result.state.draft = input.value;
  }
  chatPromptHistoryState[surface] = result.state;
  if (!result.handled) return false;
  event.preventDefault();
  input.value = result.value;
  if (surface === "session") {
    if (typeof updateSessionComposerState === "function") updateSessionComposerState();
  } else if (typeof updateCoordinatorComposerState === "function") {
    updateCoordinatorComposerState();
  }
  return true;
}

function handleChatComposerAgentCycle(surface, event) {
  if (!event || !event.shiftKey || event.key !== "Tab") return false;
  event.preventDefault();
  if (surface === "coordinator") {
    const select = $("chat-agent-select");
    if (!select) {
      setMessage("No Coordinator Chat agent selector is available.");
      return true;
    }
    const options = Array.from(select.options || []).map((option) => {
      const data = option.dataset || {};
      let mode = data.mode;
      if (mode == null && typeof option.getAttribute === "function") {
        mode = option.getAttribute("data-mode");
      }
      let enabled = data.enabled;
      if (enabled == null && typeof option.getAttribute === "function") {
        enabled = option.getAttribute("data-enabled");
      }
      return {
        value: String(option.value || ""),
        disabled: !!option.disabled,
        mode: mode == null ? "" : String(mode),
        enabled: enabled == null ? undefined : enabled,
      };
    });
    const next = chatAgentCycleOptions(options, String(select.value || ""), 1);
    if (!next) {
      setMessage("No enabled Coordinator Chat agent is available to cycle to.");
      return true;
    }
    select.value = next;
    const saveBtn = $("chat-model-save-btn");
    if (saveBtn) saveBtn.click();
    setMessage("Coordinator Chat agent: " + next);
    return true;
  }
  if (surface === "session") {
    setMessage(
      "Shift+Tab agent cycling is only available in Coordinator Chat; " +
        "card session agent switching is not supported."
    );
    return true;
  }
  setMessage("Shift+Tab agent cycling is only available in Coordinator Chat.");
  return true;
}

loadChatPromptHistoryFromStorage();

const chatCommandPaletteState = {
  open: false,
  surface: "coordinator",
  query: "",
  index: 0,
  items: [],
};

// BEGIN chat-mention-pure
// @-mention suggestion ranking/grouping (OpenCode TUI ordering: skills ->
// agents -> files) plus the composer menu option builder; extracted and
// executed by tests/chat_mention_skills.rs with node (fallback gjs) over a
// stub DOM. All user/agent text is assigned via textContent, never HTML.
function chatMentionMatchScore(text, query) {
  var t = String(text == null ? "" : text).toLowerCase();
  var q = String(query == null ? "" : query).trim().toLowerCase();
  if (q.charAt(0) === "@") q = q.slice(1);
  if (!q) return 0;
  if (!t) return -1;
  var idx = t.indexOf(q);
  if (idx === 0) return 0; // prefix match ranks first
  if (idx > 0) return 1; // substring next
  // Fuzzy subsequence match ranks last.
  var ti = 0;
  for (var qi = 0; qi < q.length; qi += 1) {
    var found = t.indexOf(q.charAt(qi), ti);
    if (found === -1) return -1;
    ti = found + 1;
  }
  return 2;
}

function chatMentionTypeLabel(kind) {
  var k = String(kind == null ? "" : kind).trim().toLowerCase();
  if (k === "skill" || k === "agent" || k === "file") return k;
  return "";
}

function chatMentionDedupeAgents(entries) {
  var list = Array.isArray(entries) ? entries : [];
  var seen = new Set();
  var out = [];
  for (var i = 0; i < list.length; i += 1) {
    var entry = list[i] || {};
    var name = String(entry.name == null ? "" : entry.name).trim();
    if (!name) continue;
    var key = name.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(entry);
  }
  return out;
}

// Rank mention suggestions with the TUI group ordering (skills first, then
// agents, then files). Skills/agents are filtered and ranked by
// prefix/substring/fuzzy match on name/description; file results from
// /api/fs/find are kept (the upstream already matched them) and sorted to
// the end of their group when they do not match client-side. Agents are
// stably deduped by name (first occurrence wins). Returns menu items with
// label/value/description/kind/typeLabel; value is the "@name " insertion.
function chatMentionRankItems(groups, query, limit) {
  var q = String(query == null ? "" : query);
  var items = [];
  function addGroup(list, kind, fields, keepUnmatched) {
    var arr = Array.isArray(list) ? list : [];
    var ranked = [];
    for (var i = 0; i < arr.length; i += 1) {
      var entry = arr[i] || {};
      var name = String(entry.name == null ? "" : entry.name).trim();
      if (!name) continue;
      var best = -1;
      for (var f = 0; f < fields.length; f += 1) {
        var score = chatMentionMatchScore(entry[fields[f]], q);
        if (score >= 0 && (best < 0 || score < best)) best = score;
      }
      if (best < 0 && !keepUnmatched) continue;
      ranked.push({ score: best < 0 ? 3 : best, index: i, name: name, entry: entry });
    }
    ranked.sort(function (a, b) {
      if (a.score !== b.score) return a.score - b.score;
      return a.index - b.index;
    });
    for (var j = 0; j < ranked.length; j += 1) {
      var r = ranked[j];
      var typeLabel = chatMentionTypeLabel(kind);
      var description = String(r.entry.description == null ? "" : r.entry.description);
      items.push({
        label: "@" + r.name,
        value: "@" + r.name + " ",
        description: description || typeLabel,
        kind: kind,
        typeLabel: typeLabel,
      });
    }
  }
  var g = groups || {};
  addGroup(g.skills, "skill", ["name", "description"], false);
  addGroup(chatMentionDedupeAgents(g.agents), "agent", ["name", "description"], false);
  addGroup(g.files, "file", ["name", "description", "path"], true);
  var cap = Number(limit);
  if (!isFinite(cap) || cap <= 0) cap = 12;
  return items.slice(0, Math.floor(cap));
}

// Build one composer menu option (slash or @-mention): label, optional
// description and — for mention items — a right-aligned type tag
// (skill/agent/file). ARIA option semantics stay identical to the previous
// inline renderer; all text goes through textContent so hostile
// names/descriptions can never inject markup.
function chatComposerMenuItemElement(item, optionId, isActive) {
  var entry = item || {};
  var btn = document.createElement("button");
  btn.type = "button";
  btn.id = String(optionId);
  btn.className = "chat-composer-menu-item" + (isActive ? " is-active" : "");
  btn.setAttribute("role", "option");
  btn.setAttribute("aria-selected", isActive ? "true" : "false");
  var label = document.createElement("span");
  label.className = "chat-composer-menu-label";
  label.textContent = String(entry.label == null ? "" : entry.label);
  btn.appendChild(label);
  if (entry.description) {
    var desc = document.createElement("span");
    desc.className = "chat-composer-menu-desc";
    desc.textContent = String(entry.description);
    btn.appendChild(desc);
  }
  var typeLabel = chatMentionTypeLabel(entry.typeLabel || entry.kind);
  if (typeLabel) {
    var kind = document.createElement("span");
    kind.className = "chat-composer-menu-kind";
    kind.textContent = typeLabel;
    btn.appendChild(kind);
  }
  return btn;
}
// END chat-mention-pure

const chatComposerMenus = {
  coordinator: { items: [], index: 0, kind: null },
  session: { items: [], index: 0, kind: null },
};
const chatMentionRequestSeq = { coordinator: 0, session: 0 };
const CHAT_COMPOSER_HINT_DEFAULT = "Enter to send · Shift+Enter for a new line · Shift+Tab cycle agent · Ctrl+P command palette";
const CHAT_COMPOSER_HINT_SLASH = "↑↓ navigate · Tab complete · Enter run · Esc close";
const CHAT_COMPOSER_HINT_MENTION = "↑↓ navigate · Tab complete · Enter insert · Esc close";

function chatComposerInputEl(surface) {
  return surface === "session" ? $("session-chat-input") : $("coordinator-chat-input");
}
function chatComposerMenuEl(surface) {
  return surface === "session"
    ? $("session-chat-composer-menu")
    : $("coordinator-chat-composer-menu");
}
function chatComposerHintEl(surface) {
  return surface === "session" ? $("session-chat-hint") : $("coordinator-chat-hint");
}
function chatComposerCommandOutputEl(surface) {
  return surface === "session"
    ? $("session-chat-command-output")
    : $("coordinator-chat-command-output");
}

function renderChatCommandOutput(surface, text, isError) {
  const el = chatComposerCommandOutputEl(surface);
  if (!el) return;
  const content = String(text == null ? "" : text);
  if (!content) {
    clearChatCommandOutput(surface);
    return;
  }
  el.textContent = content;
  el.hidden = false;
  el.classList.toggle("is-error", !!isError);
}

function clearChatCommandOutput(surface) {
  const el = chatComposerCommandOutputEl(surface);
  if (!el) return;
  el.textContent = "";
  el.hidden = true;
  el.classList.remove("is-error");
}

// Single place that keeps the combobox's expanded/active-option state in
// sync with the listbox, shared by the render and hide paths.
function setChatComposerInputAria(input, expanded, activeDescendant) {
  if (!input) return;
  input.setAttribute("aria-expanded", expanded ? "true" : "false");
  if (activeDescendant) input.setAttribute("aria-activedescendant", activeDescendant);
  else input.removeAttribute("aria-activedescendant");
}

function hideChatComposerMenu(surface) {
  const menu = chatComposerMenus[surface];
  if (menu) { menu.items = []; menu.index = 0; menu.kind = null; }
  // Drop the combobox references before the options they point at.
  setChatComposerInputAria(chatComposerInputEl(surface), false, "");
  const el = chatComposerMenuEl(surface);
  if (el) { el.hidden = true; el.innerHTML = ""; }
  const hint = chatComposerHintEl(surface);
  if (hint) {
    // Shell/read-only composers own the hint text; otherwise restore the
    // default chat hint.
    const shellState = chatShellModeStateFor(surface);
    hint.textContent =
      shellState.shell || shellState.readOnly
        ? shellState.hint
        : CHAT_COMPOSER_HINT_DEFAULT;
    hint.classList.remove("is-menu-open");
  }
}

function renderChatComposerMenu(surface) {
  const el = chatComposerMenuEl(surface);
  const menu = chatComposerMenus[surface];
  if (!el || !menu || menu.items.length === 0) { hideChatComposerMenu(surface); return; }
  el.innerHTML = "";
  el.hidden = false;
  el.setAttribute("role", "listbox");
  el.setAttribute("aria-label", "Composer suggestions");
  const ariaState = chatComposerAriaState(el.id, menu.items.length, menu.index, true);
  menu.items.forEach((item, i) => {
    const btn = chatComposerMenuItemElement(item, ariaState.optionIds[i], i === menu.index);
    // Static markup (no user/agent text): the active-row caret, hidden by
    // CSS until the row is selected.
    btn.insertAdjacentHTML(
      "afterbegin",
      '<span class="chat-composer-menu-glyph" aria-hidden="true">❯</span>'
    );
    btn.addEventListener("mousedown", (e) => e.preventDefault());
    btn.addEventListener("click", () => selectChatComposerMenuItem(surface, i));
    el.appendChild(btn);
  });
  const input = chatComposerInputEl(surface);
  if (input) {
    input.setAttribute("role", "combobox");
    input.setAttribute("aria-haspopup", "listbox");
    input.setAttribute("aria-autocomplete", "list");
    input.setAttribute("aria-controls", el.id);
  }
  const hint = chatComposerHintEl(surface);
  if (hint) {
    hint.textContent =
      menu.kind === "mention" ? CHAT_COMPOSER_HINT_MENTION : CHAT_COMPOSER_HINT_SLASH;
    hint.classList.add("is-menu-open");
  }
  setChatComposerInputAria(input, ariaState.expanded, ariaState.activeDescendant);
}

function selectChatComposerMenuItem(surface, index) {
  const menu = chatComposerMenus[surface];
  const input = chatComposerInputEl(surface);
  if (!menu || !input) return;
  const item = menu.items[index];
  if (!item) return;
  const value = input.value;
  const caret = typeof input.selectionStart === "number" ? input.selectionStart : value.length;
  const before = value.slice(0, caret);
  let start = 0;
  if (menu.kind === "mention") {
    const m = before.match(/(^|[\s])@([^\s@]*)$/);
    start = m ? before.length - m[2].length - 1 : caret;
  }
  // Slash items replace the whole `/query` typed so far (it starts the
  // composer); mentions replace just the `@query` token.
  input.value = value.slice(0, start) + item.value + value.slice(caret);
  const pos = start + item.value.length;
  hideChatComposerMenu(surface);
  input.focus();
  try { input.setSelectionRange(pos, pos); } catch (e) { /* noop */ }
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

function handleChatComposerMenuKeydown(surface, event) {
  const el = chatComposerMenuEl(surface);
  const menu = chatComposerMenus[surface];
  if (!el || el.hidden || !menu || menu.items.length === 0) return false;
  if (chatShellModeStateFor(surface).shell) {
    hideChatComposerMenu(surface);
    return false;
  }
  const count = menu.items.length;
  if (
    event.key === "ArrowDown" ||
    event.key === "ArrowUp" ||
    event.key === "Home" ||
    event.key === "End" ||
    event.key === "PageUp" ||
    event.key === "PageDown"
  ) {
    event.preventDefault();
    let next = menu.index;
    if (event.key === "ArrowDown") next += 1;
    else if (event.key === "ArrowUp") next -= 1;
    else if (event.key === "Home") next = 0;
    else if (event.key === "End") next = count - 1;
    else if (event.key === "PageUp") next -= 5;
    else if (event.key === "PageDown") next += 5;
    menu.index = ((next % count) + count) % count;
    renderChatComposerMenu(surface);
    return true;
  }
  if (event.key === "Tab" && !event.shiftKey) {
    event.preventDefault();
    selectChatComposerMenuItem(surface, menu.index);
    return true;
  }
  if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
    const input = chatComposerInputEl(surface);
    const activeItem = menu.items[menu.index] || {};
    const value = input ? input.value : "";
    const caret = input && typeof input.selectionStart === "number"
      ? input.selectionStart
      : value.length;
    if (
      menu.kind === "slash" &&
      chatSlashEnterActsAsExecute(menu.kind, activeItem.name || "", value, caret)
    ) {
      hideChatComposerMenu(surface);
      return false;
    }
    event.preventDefault();
    selectChatComposerMenuItem(surface, menu.index);
    return true;
  }
  if (event.key === "Escape") {
    event.preventDefault();
    hideChatComposerMenu(surface);
    return true;
  }
  return false;
}

// ---------------------------------------------------------------------------
// Board chat command palette (OpenCode TUI Ctrl+P parity). Opened with Ctrl+P
// for the active chat tab/surface, it searches grouped board-relevant actions,
// reuses the existing board flows in executeChatCommandPaletteAction, and
// explains TUI-only actions honestly via #chat-command-palette-status.
function activeChatPaletteSurface() {
  const active = chatTabsActive(chatTabsState);
  if (active && active.kind === "session") return "session";
  return "coordinator";
}

function openChatCommandPalette(surface) {
  const palette = $("chat-command-palette");
  if (!palette) return;
  const chosen =
    surface === "session" || surface === "coordinator"
      ? surface
      : activeChatPaletteSurface();
  const frame = $("chat-frame");
  if (frame && frame.classList && frame.classList.contains("chat-collapsed")) {
    frame.classList.remove("chat-collapsed");
    const section = $("coordinator-chat-section");
    if (section && section.classList) {
      section.classList.remove("chat-collapsed");
    }
    const bodyWrap = $("coordinator-chat-body-wrap");
    if (bodyWrap) bodyWrap.hidden = false;
    const toggleBtn = $("coordinator-chat-toggle-btn");
    if (toggleBtn) {
      toggleBtn.textContent = "Hide chat";
      toggleBtn.setAttribute("aria-expanded", "true");
    }
  }
  chatCommandPaletteState.open = true;
  chatCommandPaletteState.surface = chosen;
  chatCommandPaletteState.query = "";
  chatCommandPaletteState.index = 0;
  chatCommandPaletteState.items = [];
  palette.hidden = false;
  const statusEl = $("chat-command-palette-status");
  if (statusEl) statusEl.textContent = "";
  const search = $("chat-command-palette-search");
  if (search) {
    search.value = "";
    search.setAttribute("aria-expanded", "true");
  }
  renderChatCommandPalette();
  if (search && typeof search.focus === "function") {
    try { search.focus(); } catch (e) { /* ignore */ }
  }
}

function closeChatCommandPalette(options) {
  const palette = $("chat-command-palette");
  const opts = options || {};
  if (palette) palette.hidden = true;
  chatCommandPaletteState.open = false;
  chatCommandPaletteState.query = "";
  chatCommandPaletteState.index = 0;
  chatCommandPaletteState.items = [];
  const search = $("chat-command-palette-search");
  if (search) {
    search.setAttribute("aria-expanded", "false");
    search.removeAttribute("aria-activedescendant");
  }
  if (opts.restoreFocus === false) return;
  const surface = activeChatPaletteSurface();
  const composer = chatComposerInputEl(surface);
  if (composer && typeof composer.focus === "function") {
    try { composer.focus(); } catch (e) { /* ignore */ }
  }
}

function renderChatCommandPalette() {
  const palette = $("chat-command-palette");
  const listEl = $("chat-command-palette-list");
  const searchEl = $("chat-command-palette-search");
  if (!listEl) return;
  const surface = chatCommandPaletteState.surface || activeChatPaletteSurface();
  const actions = chatPaletteActionsForSurface(surface);
  const query =
    searchEl && searchEl.value !== undefined
      ? searchEl.value
      : chatCommandPaletteState.query;
  chatCommandPaletteState.query = String(query == null ? "" : query);
  const filtered = chatPaletteFilterActions(actions, chatCommandPaletteState.query);
  const groups = chatPaletteGroupActions(filtered);
  const items = [];
  for (let g = 0; g < groups.length; g += 1) {
    for (let i = 0; i < groups[g].items.length; i += 1) {
      items.push(groups[g].items[i]);
    }
  }
  chatCommandPaletteState.items = items;
  if (!items.length) {
    chatCommandPaletteState.index = -1;
  } else if (
    chatCommandPaletteState.index < 0 ||
    chatCommandPaletteState.index >= items.length
  ) {
    chatCommandPaletteState.index = 0;
  }
  const open = !!(palette && !palette.hidden) && chatCommandPaletteState.open;
  const listId = listEl.id || "chat-command-palette-list";
  const ariaState = chatPaletteAriaState(
    listId,
    items.length,
    chatCommandPaletteState.index,
    open
  );
  if (searchEl) {
    searchEl.setAttribute("aria-expanded", ariaState.expanded ? "true" : "false");
    if (ariaState.activeDescendant) {
      searchEl.setAttribute("aria-activedescendant", ariaState.activeDescendant);
    } else {
      searchEl.removeAttribute("aria-activedescendant");
    }
  }
  listEl.innerHTML = "";
  let optionIndex = 0;
  groups.forEach((group) => {
    const groupEl = document.createElement("div");
    groupEl.className = "chat-palette-group";
    groupEl.setAttribute("role", "group");
    groupEl.setAttribute("aria-label", group.group);
    const heading = document.createElement("div");
    heading.className = "chat-palette-group-label";
    heading.textContent = group.group;
    groupEl.appendChild(heading);
    group.items.forEach((action) => {
      const idx = optionIndex;
      optionIndex += 1;
      const option = document.createElement("button");
      option.type = "button";
      option.id = ariaState.optionIds[idx];
      option.className =
        "chat-palette-option" +
        (idx === chatCommandPaletteState.index ? " is-active" : "") +
        (action.unsupported ? " is-unsupported" : "");
      option.setAttribute("role", "option");
      option.setAttribute("aria-selected", idx === chatCommandPaletteState.index ? "true" : "false");
      option.setAttribute("data-chat-palette-action", action.id);
      const label = document.createElement("span");
      label.className = "chat-palette-label";
      label.textContent = action.label;
      option.appendChild(label);
      if (action.unsupported) {
        const badge = document.createElement("span");
        badge.className = "chat-palette-unsupported";
        badge.textContent = "TUI-only";
        option.appendChild(badge);
      }
      const shortcut = document.createElement("span");
      shortcut.className = "chat-palette-shortcut";
      shortcut.textContent = action.shortcut || "";
      option.appendChild(shortcut);
      option.addEventListener("mousedown", (event) => event.preventDefault());
      option.addEventListener("click", () => {
        executeChatCommandPaletteAction(action, surface);
      });
      groupEl.appendChild(option);
    });
    listEl.appendChild(groupEl);
  });
}

function handleChatCommandPaletteKeydown(event) {
  const palette = $("chat-command-palette");
  if (!palette || palette.hidden) return false;
  const key = event && event.key;
  if (key === "Escape") {
    event.preventDefault();
    closeChatCommandPalette();
    return true;
  }
  if (key === "Tab") {
    const focusable = Array.from(
      palette.querySelectorAll(
        'button:not([disabled]), textarea:not([disabled]), input:not([disabled]), select:not([disabled]), a[href], [tabindex]:not([tabindex="-1"])'
      )
    ).filter((el) => !el.hidden && el.offsetParent !== null);
    if (focusable.length === 0) {
      event.preventDefault();
      return true;
    }
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    } else if (!palette.contains(document.activeElement)) {
      event.preventDefault();
      first.focus();
    }
    return true;
  }
  if (
    key === "ArrowUp" ||
    key === "ArrowDown" ||
    key === "Home" ||
    key === "End" ||
    key === "PageUp" ||
    key === "PageDown"
  ) {
    event.preventDefault();
    const items = chatCommandPaletteState.items || [];
    chatCommandPaletteState.index = chatPaletteNavigate(
      chatCommandPaletteState.index,
      key,
      items.length,
      8
    );
    renderChatCommandPalette();
    return true;
  }
  if (key === "Enter" && !event.isComposing) {
    event.preventDefault();
    const items = chatCommandPaletteState.items || [];
    const action = items[chatCommandPaletteState.index];
    if (action) {
      executeChatCommandPaletteAction(
        action,
        chatCommandPaletteState.surface || activeChatPaletteSurface()
      );
    }
    return true;
  }
  return false;
}

async function executeChatCommandPaletteAction(actionOrId, surfaceOverride) {
  const surface = surfaceOverride || chatCommandPaletteState.surface || activeChatPaletteSurface();
  const action =
    typeof actionOrId === "string"
      ? chatPaletteActionsForSurface(surface).find((item) => item.id === actionOrId)
      : actionOrId;
  if (!action || !action.id) return false;
  const statusEl = $("chat-command-palette-status");
  const explain = (reason) => {
    if (statusEl) statusEl.textContent = reason;
    setMessage(reason);
    return false;
  };
  if (action.unsupported) {
    return explain(action.reason || "TUI-only action: not available in the board chat UI.");
  }
  if (
    surface === "session" &&
    (action.id === "switch-agent" || action.id === "switch-model")
  ) {
    return explain(
      action.id === "switch-agent"
        ? "Agent switching is available in Coordinator Chat, not from a card-session tab."
        : "Model switching is available in Coordinator Chat, not from a card-session tab."
    );
  }
  if (surface === "session" && action.id === "new-session") {
    return explain(
      "New card sessions are started by dispatching a card; board chat cannot create a new session from a card-session tab. Use New session on the Coordinator tab for a fresh coordinator chat."
    );
  }
  closeChatCommandPalette();
  if (statusEl) statusEl.textContent = "";
  switch (action.id) {
    case "switch-chat-tab": {
      const tabs = (chatTabsState.tabs || []).filter(Boolean);
      if (tabs.length > 1) {
        const active = chatTabsActive(chatTabsState);
        const idx = tabs.findIndex(
          (tab) => tab && active && String(tab.id) === String(active.id)
        );
        const next = tabs[(idx + 1 + tabs.length) % tabs.length];
        if (next) {
          activateChatTab(next.id);
          const nextComposer = chatComposerInputEl(activeChatPaletteSurface());
          if (nextComposer && typeof nextComposer.focus === "function") {
            try { nextComposer.focus(); } catch (e) { /* ignore */ }
          }
        }
      } else if (currentCard && currentCard.id) {
        openChatTab(chatTabSpecForCard(currentCard));
        const nextComposer = chatComposerInputEl(activeChatPaletteSurface());
        if (nextComposer && typeof nextComposer.focus === "function") {
          try { nextComposer.focus(); } catch (e) { /* ignore */ }
        }
      } else {
        setMessage("Only the Coordinator chat tab is open. Open a card session to add another tab.");
      }
      return true;
    }
    case "switch-coordinator-session": {
      const sessions = Array.isArray(coordinatorChatSessions) ? coordinatorChatSessions : [];
      if (!sessions.length) {
        setMessage("No coordinator chat sessions to switch to.");
        return true;
      }
      const currentIdx = sessions.findIndex(
        (item) =>
          item &&
          String(item.id || "") === String(activeCoordinatorSessionId || "")
      );
      const next = sessions[(currentIdx + 1 + sessions.length) % sessions.length];
      if (next) await activateCoordinatorChatSession(next.id);
      return true;
    }
    case "switch-agent":
    case "switch-model": {
      if (action.id === "switch-model") {
        const providerEl = $("chat-provider-select");
        const currentModelEl = $("chat-model-select");
        populateChatModelSelect(
          providerEl ? String(providerEl.value || "").trim() : "",
          currentModelEl ? currentModelEl.value : ""
        );
      }
      const select = $(
        action.id === "switch-agent" ? "chat-agent-select" : "chat-model-select"
      );
      if (!select) {
        setMessage(
          "No chat " + (action.id === "switch-agent" ? "agent" : "model") + " selector is available."
        );
        return true;
      }
      const optionCount = select.options ? select.options.length : 0;
      if (optionCount > 1) {
        select.selectedIndex = (select.selectedIndex + 1) % optionCount;
        select.dispatchEvent(new Event("change", { bubbles: true }));
      }
      try { select.focus(); } catch (e) { /* ignore */ }
      const saveBtn = $("chat-model-save-btn");
      if (saveBtn) saveBtn.click();
      return true;
    }
    case "project-settings":
      await openProjectSettingsModal();
      return true;
    case "card-diff": {
      const card = activeSessionCommandCard();
      if (!card) {
        setMessage("Open a card session to view its diff.");
        return true;
      }
      if (!currentCard || String(currentCard.id) !== String(card.id)) {
        await openDrawer(card);
      }
      const diffBtn = $("drawer-view-diff-btn");
      if (diffBtn) diffBtn.click();
      return true;
    }
    case "session-info": {
      const panel = $("session-viewer-session-info");
      if (panel) panel.hidden = false;
      await loadSessionInfo();
      return true;
    }
    case "refresh": {
      if (surface === "session") {
        // Standalone subagent view: reload by bare session id (reflects
        // completion) without touching coordinator-chat state, matching the
        // session viewer Refresh button.
        if (viewedSessionId && !viewedSessionCardId) {
          try {
            await openSessionById(viewedSessionId);
          } catch (e) {
            setMessage("Failed to refresh the standalone session.");
            return false;
          }
          return true;
        }
        const cardId =
          activeSessionChatCardId() || lastSessionCardId || (currentCard && currentCard.id) || "";
        if (!cardId) {
          setMessage("No card session to refresh.");
          return true;
        }
        await loadSessionMessages(cardId).catch(() => {});
        const bodyEl = $("session-viewer-body");
        if (bodyEl) bodyEl.scrollTop = bodyEl.scrollHeight;
        setMessage("Refreshed session.");
        return true;
      }
      if (!currentProjectId || isAllProjectsView) {
        setMessage("Select a project first to refresh Coordinator Chat.");
        return true;
      }
      await loadCoordinatorChat(currentProjectId).catch(() => {});
      await loadBoard(currentProjectId).catch(() => {});
      setMessage("Refreshed chat.");
      return true;
    }
    case "new-session": {
      const clearBtn = $("coordinator-chat-clear-btn");
      if (clearBtn) clearBtn.click();
      else setMessage("Coordinator chat New session is unavailable.");
      return true;
    }
    case "compact":
    case "undo":
    case "redo":
    case "help": {
      if (surface === "session") {
        const sessionCard = activeSessionCommandCard();
        if (!sessionCard || !sessionCard.id) {
          return explain("/" + action.id + " needs an open card session.");
        }
        if (viewedSessionId) {
          return explain(
            "Go back to the card session before running /" + action.id + "."
          );
        }
      } else if (!currentProjectId || isAllProjectsView) {
        return explain(
          "Select a project first to run /" + action.id + " in Coordinator Chat."
        );
      }
      await submitChatSlashCommand(
        surface,
        { name: action.id, text: "" },
        [],
        { preserveComposer: true }
      );
      return true;
    }
    case "shell-mode": {
      if (surface === "session" && chatShellModeReadOnly("session")) {
        return explain("Go back to the card session before using shell mode.");
      }
      const input = chatComposerInputEl(surface);
      if (!input) {
        return explain("No chat composer is available for shell mode.");
      }
      if (!/^\s*!/.test(String(input.value || ""))) {
        input.value = "!" + String(input.value || "");
        input.dispatchEvent(new Event("input", { bubbles: true }));
      }
      if (typeof input.focus === "function") {
        try { input.focus(); } catch (e) { /* ignore */ }
      }
      setMessage("Shell mode enabled — type a command and press Enter.");
      return true;
    }
    case "copy-session-id": {
      const sessionId = openInOpenCodeSessionId(surface);
      if (!sessionId) {
        setMessage("No session ID to copy yet.");
        return true;
      }
      const copied = await copyChatText(sessionId);
      setMessage(copied ? "Copied session ID." : "Copy failed.");
      return true;
    }
    case "open-in-opencode": {
      const menu =
        document.querySelector(
          '[data-open-in-opencode][data-surface="' + surface + '"]'
        ) || document.querySelector("[data-open-in-opencode]");
      if (menu) {
        await handleOpenInOpenCodeAction(menu, "desktop");
      } else {
        const sessionId = openInOpenCodeSessionId(surface);
        if (sessionId) {
          const copied = await copyChatText(sessionId);
          setMessage(copied ? "Copied session ID." : "No OpenCode session menu is available.");
        } else {
          setMessage("No OpenCode session is available to open yet.");
        }
      }
      return true;
    }
    case "jump-latest": {
      if (surface === "session") {
        chatShellScrollToBottom($("session-viewer-body"));
        setChatJumpLatestVisible("session-viewer-jump-latest", false);
      } else {
        chatShellScrollToBottom($("coordinator-chat-messages"));
        setChatJumpLatestVisible("coordinator-chat-jump-latest", false);
      }
      return true;
    }
    default:
      setMessage("Unknown chat command: " + action.id);
      return false;
  }
}

async function chatMentionItems(surface, query, seq) {
  // Stale-request guard: a newer keystroke (or tab/project switch) bumps
  // chatMentionRequestSeq[surface]; late responses must not render.
  const stale = () => typeof seq === "number" && seq !== chatMentionRequestSeq[surface];
  let pid = currentProjectId;
  if (surface === "session") {
    // Follow the active session tab's card (not a stale currentCard) so
    // mentions suggest the right project's skills/agents/files.
    const activeCardId = activeSessionChatCardId();
    const activeCard = activeSessionChatCard() || sessionCardForChat(activeCardId);
    pid = (activeCard && activeCard.project_id) || currentProjectId;
  }
  // Agents: host-global OpenCode agents plus this project's agents; the
  // pure ranker stably dedupes them by slug (no duplicate agents).
  const agents = [];
  for (const a of coordinatorChatOpencodeAgents || []) {
    agents.push({
      name: a.id || a.slug || a.name || "",
      description: a.description || a.name || "",
    });
  }
  for (const a of (pid && agentsByProjectId[String(pid)]) || []) {
    agents.push({
      name: a.slug || a.id || a.name || "",
      description: a.description || a.name || "",
    });
  }
  const skills = [];
  const files = [];
  if (pid && !stale()) {
    // Skills first (TUI ordering); an unavailable skill API must not break
    // agent/file suggestions.
    try {
      const data = await fetchJson(`/api/projects/${pid}/opencode/skills`);
      if (stale()) return [];
      for (const s of asArray(data, ["skills", "data"])) {
        const name = (s && (s.name || s.slug)) || "";
        if (!name) continue;
        skills.push({ name: String(name), description: (s && s.description) || "" });
      }
    } catch (e) { /* skill API unavailable: agents/files still offered */ }
    try {
      const data = await fetchJson(`/api/projects/${pid}/opencode/files?q=${encodeURIComponent(query || "")}`);
      if (stale()) return [];
      for (const f of asArray(data, ["data", "files"])) {
        const path = (f && (f.path || f.name)) || "";
        if (!path) continue;
        files.push({ name: String(path), description: (f && f.type) || "" });
      }
    } catch (e) { /* skills/agents still offered */ }
  }
  return chatMentionRankItems({ skills: skills, agents: agents, files: files }, query, 12);
}

async function updateChatComposerMenu(surface) {
  const input = chatComposerInputEl(surface);
  if (!input) return;
  const shellState = chatShellModeStateFor(surface, input.value);
  if (shellState.shell || shellState.readOnly) {
    hideChatComposerMenu(surface);
    return;
  }
  const seq = ++chatMentionRequestSeq[surface];
  const value = input.value;
  const caret = typeof input.selectionStart === "number" ? input.selectionStart : value.length;
  const before = value.slice(0, caret);
  const slashToken = chatSlashTokenAt(value, caret);
  if (slashToken) {
    const commands = await loadChatSlashCommands();
    if (seq !== chatMentionRequestSeq[surface]) return;
    const menu = chatComposerMenus[surface];
    menu.kind = "slash";
    menu.items = chatSlashFilterCommands(commands, slashToken.query).map((c) => ({
      label: "/" + c.name,
      value: "/" + c.name + " ",
      description: c.description || (c.builtin ? "built-in" : "custom command"),
      kind: "slash",
      name: c.name,
    }));
    menu.index = 0;
    renderChatComposerMenu(surface);
    return;
  }
  const mention = before.match(/(^|[\s])@([^\s@]*)$/);
  if (mention) {
    await updateChatMentionMenu(surface, mention[2], seq);
    return;
  }
  hideChatComposerMenu(surface);
}

// @-mention menu: file suggestions (upstream /api/fs/find via the board
// proxy) plus agent mentions for the composer's project.
async function updateChatMentionMenu(surface, query, seq) {
  const items = await chatMentionItems(surface, query, seq);
  if (seq !== chatMentionRequestSeq[surface]) return;
  const menu = chatComposerMenus[surface];
  menu.kind = "mention";
  menu.items = items;
  menu.index = 0;
  renderChatComposerMenu(surface);
}

// Route a parsed slash command to its board endpoint. Unknown names are
// explained locally and the composer text is kept; `/help` renders the
// server's explanation. Returns true when the command was dispatched.
async function submitChatSlashCommand(surface, slash, files, options) {
  const preserveComposer = !!(options && options.preserveComposer);
  const commands = await loadChatSlashCommands();
  const resolved = chatSlashResolveCommand(commands, slash && slash.name);
  const input = chatComposerInputEl(surface);
  if (!resolved) {
    const name = slash && slash.name ? slash.name : "";
    const available = commands.map((c) => "/" + c.name).join(", ");
    const message = `Unknown slash command /${name}. Available commands: ${available}. Try /help for details.`;
    hideChatComposerMenu(surface);
    renderChatCommandOutput(surface, message, true);
    setMessage(message);
    return false;
  }
  const cardId = surface === "session" ? activeSessionChatCardId() : "";
  const viewed = surface === "session" ? (viewedSessionId || "") : "";
  const target = chatSlashCommandTarget(surface, currentProjectId, cardId, viewed);
  if (!target.ok) {
    renderChatCommandOutput(surface, target.error, true);
    setMessage(target.error);
    return false;
  }
  const busy = surface === "session"
    ? (sessionChatSendInFlight || sessionChatRunning)
    : coordinatorChatSendInFlight;
  const payload = { name: resolved.name, text: (slash && slash.text) || "" };
  if (files && files.length) payload.files = files;
  if (busy) payload.delivery = "queue";
  if (input && !preserveComposer) input.value = "";
  hideChatComposerMenu(surface);
  clearChatCommandOutput(surface);
  try {
    const result = await fetchJson(target.url, jsonOptions("POST", payload));
    const help = result && typeof result.help === "string" && result.help ? result.help : "";
    const outputText = help
      || (result && typeof result.output === "string" ? result.output : "")
      || (result && typeof result.text === "string" ? result.text : "")
      || (result && typeof result.message === "string" ? result.message : "");
    if (outputText) renderChatCommandOutput(surface, outputText, false);
    if (help) {
      setMessage(help);
    } else if (surface === "coordinator") {
      await loadCoordinatorChat(currentProjectId).catch(() => {});
      await loadBoard(currentProjectId).catch(() => {});
    } else {
      const activeCardId = activeSessionChatCardId();
      if (cardId && String(activeCardId) === String(cardId)) {
        await loadSessionMessages(cardId).catch(() => {});
      } else {
        const sendTab = findChatTabByCardId(cardId);
        if (sendTab) sendTab.needsRefresh = true;
      }
    }
    return true;
  } catch (e) {
    const message = `Slash command /${resolved.name} failed: ${e.message}`;
    renderChatCommandOutput(surface, message, true);
    setMessage(message);
    if (input && !preserveComposer && !input.value) {
      input.value = "/" + resolved.name + (slash && slash.text ? " " + slash.text : "");
      input.focus();
    }
    return false;
  }
}

// Drag-and-drop file attachment onto a composer form: dropped files go
// through the same pick/paste path (chips + removable) as picker input.
function bindChatComposerDrop(dropEl, onFiles) {
  if (!dropEl || dropEl.dataset.chatDropBound) return;
  dropEl.dataset.chatDropBound = "1";
  for (const type of ["dragenter", "dragover"]) {
    dropEl.addEventListener(type, (event) => {
      event.preventDefault();
      dropEl.classList.add("chat-composer-drop-ready");
    });
  }
  dropEl.addEventListener("dragleave", () => dropEl.classList.remove("chat-composer-drop-ready"));
  dropEl.addEventListener("drop", async (event) => {
    event.preventDefault();
    dropEl.classList.remove("chat-composer-drop-ready");
    const files = Array.from((event.dataTransfer && event.dataTransfer.files) || []);
    if (files.length > 0) await onFiles(files);
  });
}

// Visible, removable queued-message lists (queue-while-busy).
function renderChatQueuedList(containerId, entries, onRemove) {
  const container = $(containerId);
  if (!container) return;
  container.innerHTML = "";
  (entries || []).forEach((entry, i) => {
    const chip = document.createElement("span");
    chip.className = "chat-queued-chip";
    const stateLabel = document.createElement("span");
    stateLabel.className = "chat-queued-label";
    stateLabel.textContent = "Queued";
    chip.appendChild(stateLabel);
    chip.appendChild(document.createTextNode(" "));
    const label = document.createElement("span");
    label.className = "chat-queued-text";
    label.textContent = entry.label;
    chip.appendChild(label);
    const rm = document.createElement("button");
    rm.type = "button";
    rm.textContent = "×";
    rm.setAttribute("aria-label", "Remove queued message: " + entry.label);
    rm.addEventListener("click", () => onRemove(i));
    chip.appendChild(rm);
    container.appendChild(chip);
  });
}

function queuedEntryLabel(text, files) {
  const t = String(text || "").trim();
  const n = (files || []).length;
  const base = t ? (t.length > 60 ? t.slice(0, 57) + "…" : t) : "(attachments only)";
  return n ? `${base} (+${n} file${n === 1 ? "" : "s"})` : base;
}

// A local outbox entry is visible only in the project (and coordinator
// session, when both sides know it) it was captured for. Scoping is
// render-only: entries for other targets stay queued, untouched.
function coordinatorQueueEntryMatchesCurrent(entry) {
  if (!entry || !currentProjectId || isAllProjectsView) return false;
  if (!entry.projectId || String(entry.projectId) !== String(currentProjectId)) return false;
  if (
    entry.coordinatorSessionId &&
    activeCoordinatorSessionId &&
    String(entry.coordinatorSessionId) !== String(activeCoordinatorSessionId)
  ) {
    return false;
  }
  return true;
}

// Inbox items belong to the project/session they were fetched for; after a
// project or session switch they must not render until a refresh for the
// newly selected target replaces them.
function coordinatorInboxMatchesCurrent() {
  if (!currentProjectId || isAllProjectsView) return false;
  if (
    coordinatorChatInboxProjectId &&
    String(coordinatorChatInboxProjectId) !== String(currentProjectId)
  ) {
    return false;
  }
  if (
    coordinatorChatInboxCoordinatorSessionId &&
    activeCoordinatorSessionId &&
    String(coordinatorChatInboxCoordinatorSessionId) !== String(activeCoordinatorSessionId)
  ) {
    return false;
  }
  if (
    coordinatorChatInboxSessionId &&
    coordinatorUpstreamSessionId &&
    String(coordinatorChatInboxSessionId) !== String(coordinatorUpstreamSessionId)
  ) {
    return false;
  }
  return true;
}

function renderCoordinatorChatQueue() {
  // Local outbox entries first, then the upstream inbox items (the
  // server-backed queue). Only entries captured for the currently selected
  // project/session render; removing an inbox chip cancels it upstream.
  const visibleLocal = coordinatorChatQueue
    .map((q, index) => ({ q, index }))
    .filter(({ q }) => coordinatorQueueEntryMatchesCurrent(q));
  const entries = visibleLocal.map(({ q, index }) => ({
    label: queuedEntryLabel(q.message, q.files),
    kind: "local",
    index: index,
  }));
  if (coordinatorInboxMatchesCurrent()) {
    coordinatorChatInboxItems.forEach((item) => {
      entries.push({
        label: queuedEntryLabel(item.message, []),
        kind: "inbox",
        itemId: item.id,
      });
    });
  }
  renderChatQueuedList("coordinator-chat-queue", entries, (i) => {
    const entry = entries[i];
    if (!entry) return;
    if (entry.kind === "inbox") {
      cancelCoordinatorInboxItem(entry.itemId);
      return;
    }
    coordinatorChatQueue.splice(entry.index, 1);
    saveCoordinatorChatQueue();
    renderCoordinatorChatQueue();
  });
}

function renderSessionChatQueue() {
  const activeCardId = activeSessionChatCardId();
  const visible = sessionChatQueue
    .map((q, i) => ({ q, i }))
    .filter(
      ({ q }) =>
        !!activeCardId && !!q.cardId && String(q.cardId) === String(activeCardId)
    );
  renderChatQueuedList(
    "session-chat-queue",
    visible.map(({ q }) => ({ label: queuedEntryLabel(q.text, q.files) })),
    (vi) => {
      const entry = visible[vi];
      if (entry) sessionChatQueue.splice(entry.i, 1);
      saveSessionChatQueue();
      renderSessionChatQueue();
    }
  );
}

function removeQueuedSessionMessage(index) {
  sessionChatQueue.splice(index, 1);
  saveSessionChatQueue();
  renderSessionChatQueue();
}

// Edit: load a previous own user message back into its composer for
// editing (the upstream WebUI edit affordance); Retry resends it.
function editChatMessage(surface, text) {
  const input = chatComposerInputEl(surface);
  if (!input) return;
  input.value = String(text || "");
  hideChatComposerMenu(surface);
  if (surface === "session") saveSessionDraft(); else saveCoordinatorDraft();
  input.focus();
}

function retrySessionChatMessage(text) {
  const t = String(text || "").trim();
  if (!t || !currentCard) return Promise.resolve(false);
  if (sessionChatSendInFlight || sessionChatRunning) {
    queueSessionChatMessage(t, [], currentCard.id);
    return Promise.resolve(true);
  }
  return sendSessionChatWith(t, [], currentCard.id);
}

// Strip internal ```board-actions``` blocks from transcript text so the
// coordinator's control payload never renders as conversation.
function stripBoardActionsBlocks(text) {
  return String(text == null ? "" : text).replace(/```board-actions[\s\S]*?```/g, "").trim();
}

// Robust list extraction: bare arrays, {data:[...]}, {agents:[...]}, etc.
function asArray(data, keys) {
  if (Array.isArray(data)) return data;
  if (data && typeof data === "object") {
    const candidates = keys || [];
    for (const key of candidates) {
      if (Array.isArray(data[key])) return data[key];
    }
    if (Array.isArray(data.data)) return data.data;
    if (Array.isArray(data.items)) return data.items;
    if (Array.isArray(data.results)) return data.results;
  }
  return [];
}

async function fetchJson(url, options) {
  const res = await fetch(url, options || {});
  const text = await res.text();
  let data = null;
  if (text) {
    try { data = JSON.parse(text); } catch (e) { data = text; }
  }
  if (!res.ok) {
    const msg = (data && data.error) || res.statusText || ("HTTP " + res.status);
    throw new Error(msg);
  }
  return data;
}

function jsonOptions(method, body) {
  return {
    method: method,
    headers: { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  };
}

function parseCommaList(text) {
  if (Array.isArray(text)) return text.map((s) => String(s).trim()).filter(Boolean);
  return String(text || "").split(",").map((s) => s.trim()).filter(Boolean);
}

function labelsToText(labels) {
  if (Array.isArray(labels)) return labels.join(", ");
  if (typeof labels === "string") {
    try {
      const parsed = JSON.parse(labels);
      if (Array.isArray(parsed)) return parsed.join(", ");
    } catch (e) { /* plain string */ }
    return labels;
  }
  return "";
}

function formatProviderModel(providerId, modelId, variant) {
  if (!modelId) return "default model";
  const base = providerId ? String(providerId) + "/" + String(modelId) : String(modelId);
  return variant ? base + "#" + String(variant) : base;
}

function cardModelLabel(card) {
  if (!card) return "default model";
  // A model picked for the ticket itself wins; otherwise the effective
  // model (agent_provider_id / agent_model_id / agent_variant, resolved
  // from the assigned agent, else the pinned agent, else null).
  const ticketModelId = card.model_id || card.pinned_model_id || "";
  if (ticketModelId) {
    return formatProviderModel(
      card.model_provider_id || card.provider_id || card.pinned_provider_id || card.pinned_model_provider_id,
      ticketModelId,
      card.model_variant || card.variant || card.pinned_model_variant || card.pinned_variant
    );
  }
  if (card.effective_model_id) {
    return formatProviderModel(card.effective_provider_id, card.effective_model_id, card.effective_variant);
  }
  return card.agent_model_id
    ? formatProviderModel(card.agent_provider_id, card.agent_model_id, card.agent_variant)
    : "default model";
}

function cardTicketModel(card) {
  if (!card) return { provider_id: "", model_id: "", variant: "" };
  return {
    provider_id:
      card.model_provider_id || card.provider_id || card.pinned_provider_id || card.pinned_model_provider_id || "",
    model_id: card.model_id || card.pinned_model_id || "",
    variant: card.model_variant || card.variant || card.pinned_variant || card.pinned_model_variant || "",
  };
}

// ---------------------------------------------------------------- realtime WebSocket

function setLiveIndicator(text) {
  const el = $("live-indicator");
  if (el) el.textContent = text;
  // Mirror connection state into every chat surface: idle chats announce the
  // reconnect too (accessibility live region), while busy ones transition to
  // "Refreshing transcript…" on Live instead of freezing.
  if (text === "Reconnecting…") {
    setChatConnectionActivity("Reconnecting…", "reconnecting");
  } else if (text === "Live") {
    settleChatConnectionActivity();
  }
}

// Connection restored: busy surfaces relabel to the resync, surfaces that only
// announced the reconnect settle back to idle (never a frozen "Reconnecting…").
function settleChatConnectionActivity() {
  ["coordinator", "session"].forEach((surface) => {
    const state = chatActivityStateFor(surface);
    if (!state.active || state.kind !== "reconnecting") return;
    if (state.reconnectOnly) {
      updateChatActivity(surface, { running: false });
    } else {
      updateChatActivity(surface, { running: true, label: "Refreshing transcript…", kind: "refreshing", touch: false });
    }
  });
}

function scheduleLiveReconnect() {
  if (liveIntentionalClose) return;
  if (liveReconnectTimer) return;
  setLiveIndicator("Reconnecting…");
  const delay = liveReconnectDelayMs;
  liveReconnectDelayMs = Math.min(liveReconnectDelayMs * 2, 5000);
  liveReconnectTimer = setTimeout(() => {
    liveReconnectTimer = null;
    connectLive();
  }, delay);
}

function disconnectLive() {
  liveIntentionalClose = true;
  if (liveReconnectTimer) {
    clearTimeout(liveReconnectTimer);
    liveReconnectTimer = null;
  }
  if (liveDebounceTimer) {
    clearTimeout(liveDebounceTimer);
    liveDebounceTimer = null;
  }
  if (coordinatorChatReloadTimer) {
    clearTimeout(coordinatorChatReloadTimer);
    coordinatorChatReloadTimer = null;
  }
  if (sessionUpdateReloadTimer) {
    clearTimeout(sessionUpdateReloadTimer);
    sessionUpdateReloadTimer = null;
  }
  if (liveSocket) {
    try { liveSocket.close(); } catch (e) { /* ignore */ }
    liveSocket = null;
  }
  setLiveIndicator("Reconnecting…");
}

function handleBoardChanged(event) {
  // Debounce bursts (e.g. a tick touching several cards) into one reload.
  livePendingEvent = event;
  if (liveDebounceTimer) clearTimeout(liveDebounceTimer);
  liveDebounceTimer = setTimeout(async () => {
    liveDebounceTimer = null;
    const evt = livePendingEvent;
    livePendingEvent = null;
    if (!evt) return;
    const projectId = evt.project_id;
    if (
      isAllProjectsView ||
      !currentProjectId ||
      !projectId ||
      String(projectId) === String(currentProjectId)
    ) {
      await loadBoard(currentProjectId);
      await loadCoordinatorStatus();
      await loadPermissions();
      await loadQuestions();
      // Agents created by the coordinator chat or the board CLI must show
      // up in an open Agents panel immediately (board_changed broadcast).
      const agentsPanel = $("agents-panel");
      if (agentsPanel && !agentsPanel.hidden && currentProjectId) {
        await loadAgents(currentProjectId);
      }
    }
    if (
      currentCard &&
      evt.card_id &&
      String(currentCard.id) === String(evt.card_id)
    ) {
      const drawer = $("card-drawer");
      const commentsEl = $("drawer-comments-list");
      if (drawer && !drawer.hidden && commentsEl) {
        await loadComments(currentCard);
        await loadAttachments(currentCard);
      }
      const openCardId = String(currentCard.id);
      try {
        const updated = await fetchJson(`/api/cards/${openCardId}`);
        if (updated && updated.id && currentCard && String(currentCard.id) === openCardId) {
          currentCard = updated;
          currentCardKind = cardKindOf(updated);
          updateDrawerReviewRow(updated);
        }
      } catch (e) { /* best-effort review row refresh */ }
    }
  }, 250);
}

// A pending session reload is stale once the user switched tabs: the load
// generation moved on, or the active tab no longer owns the scheduled card.
// Standalone (session-id) reloads pass no card id and only check the
// generation.
function sessionReloadTimerIsStale(scheduledGeneration, scheduledCardId) {
  if (scheduledGeneration !== sessionLoadGeneration) return true;
  if (!scheduledCardId) return false;
  const activeTab = activeSessionChatTab();
  return (
    !!activeTab &&
    String(activeTab.cardId || (activeTab.card && activeTab.card.id) || "") !==
      String(scheduledCardId)
  );
}

function handleSessionUpdate(data) {
  if (!data || data.type !== "session_update") return;
  const viewer = $("session-viewer");
  if (!viewer || viewer.hidden) return;
  const sid = String(data.session_id || data.sessionID || data.sessionId || "");
  if (!sid) return;
  const sessionCard = activeSessionChatCard() || currentCard;
  const currentSessionId = sessionCard ? String(sessionCard.session_id || "") : "";
  const viewerSessionEl = $("session-viewer-session-id");
  const viewerSessionId =
    String(currentSessionViewId() || "").trim() ||
    (viewerSessionEl ? String(viewerSessionEl.textContent || "").trim() : "");
  const matchesCurrent = !!currentSessionId && currentSessionId === sid;
  const matchesViewed = !!viewerSessionId && viewerSessionId === sid;
  if (!matchesViewed && !(matchesCurrent && !viewedSessionId)) return;
  const viewingStandalone = !viewedSessionCardId && !!viewedSessionId;
  const targetCardId = viewingStandalone
    ? null
    : (activeSessionChatCardId() || (sessionCard && sessionCard.id) || lastSessionCardId);
  if (viewingStandalone) {
    if (sessionUpdateReloadTimer) clearTimeout(sessionUpdateReloadTimer);
    const scheduledGeneration = sessionLoadGeneration;
    sessionUpdateReloadTimer = setTimeout(async () => {
      sessionUpdateReloadTimer = null;
      if (sessionReloadTimerIsStale(scheduledGeneration)) return;
      if (viewedSessionId && !viewedSessionCardId && viewedSessionId === sid) {
        await openSessionById(sid).catch(() => {});
      }
    }, chatStreamFallbackDelayMs());
    return;
  }
  if (!targetCardId) return;
  if (sessionUpdateReloadTimer) clearTimeout(sessionUpdateReloadTimer);
  const scheduledGeneration = sessionLoadGeneration;
  const scheduledCardId = targetCardId;
  sessionUpdateReloadTimer = setTimeout(async () => {
    sessionUpdateReloadTimer = null;
    // The timer is stale if the user switched tabs while it was armed: never
    // reload the outgoing card over the active tab (nor bump the generation).
    if (sessionReloadTimerIsStale(scheduledGeneration, scheduledCardId)) return;
    await loadSessionMessages(scheduledCardId).catch(() => {});
    // Slow fallback only: live per-part session_event merges drive the
    // fast path, so a bare session_update just reconciles eventually.
  }, chatStreamFallbackDelayMs());
}

function connectLive() {
  if (
    liveSocket &&
    (liveSocket.readyState === WebSocket.OPEN ||
      liveSocket.readyState === WebSocket.CONNECTING)
  ) {
    return;
  }
  liveIntentionalClose = false;
  setLiveIndicator("Reconnecting…");
  const scheme = location.protocol === "https:" ? "wss:" : "ws:";
  const socket = new WebSocket(`${scheme}//${location.host}/api/ws`);
  liveSocket = socket;
  socket.onopen = () => {
    liveReconnectDelayMs = 1000;
    setLiveIndicator("Live");
    // Missed events during a drop are unrecoverable: resync the open
    // chat surfaces on reconnect only (first connect has nothing cached).
    if (liveHasConnected) resyncOpenChatSurfaces();
    liveHasConnected = true;
  };
  socket.onmessage = (event) => {
    let data = null;
    try {
      data = JSON.parse(event.data);
    } catch (e) {
      return;
    }
    if (data && data.type === "chat_partial") {
      handleCoordinatorChatPartial(data);
    } else if (data && data.type === "chat_message") {
      handleCoordinatorChatMessageEvent(data);
    } else if (data && data.type === "session_event") {
      handleSessionStreamEvent(data);
    } else if (data && data.type === "stream_reset") {
      handleStreamReset();
    } else if (data && data.type === "session_update") {
      handleSessionUpdate(data);
    } else if (data && data.type === "board_changed") {
      handleBoardChanged(data);
    }
  };
  socket.onclose = () => {
    if (liveSocket === socket) liveSocket = null;
    setLiveIndicator("Reconnecting…");
    scheduleLiveReconnect();
  };
  socket.onerror = () => {
    setLiveIndicator("Reconnecting…");
    try { socket.close(); } catch (e) { /* ignore */ }
  };
}

// ---------------------------------------------------------------- auth

async function showAuthView() {
  $("main-layout").hidden = true;
  $("logout-btn").hidden = true;
  $("auth-view").hidden = false;
  let needsSetup = false;
  try {
    const status = await fetchJson("/api/auth/setup-status");
    needsSetup = !!(status && status.needs_setup);
  } catch (e) {
    setMessage("Could not load setup status: " + e.message);
  }
  // Toggle bootstrap/setup form vs login form.
  $("bootstrap-form").hidden = !needsSetup;
  $("login-form").hidden = needsSetup;
}

async function init() {
  let me = null;
  try {
    const res = await fetch("/api/auth/me");
    if (!res.ok) return false;
    me = await res.json();
  } catch (e) {
    return false;
  }
  currentUser = me;
  $("auth-view").hidden = true;
  $("main-layout").hidden = false;
  $("logout-btn").hidden = false;
  $("current-user").textContent = me && me.email ? me.email : "";
  const usersSection = $("users-section");
  if (usersSection) usersSection.hidden = !(me && me.is_admin);
  // These loaders are independent. Start them together so a slow project or
  // OpenCode request does not serialize the rest of the initial UI.
  const startupLoads = [
    loadProjects(),
    loadCoordinatorStatus(),
    loadDefaultModel(),
    loadOpencodeHealth(),
    loadPermissions(),
    loadQuestions(),
  ];
  if (me && me.is_admin) startupLoads.push(loadUsers());
  await Promise.all(startupLoads);
  connectLive();
  return true;
}

async function boot() {
  const authed = await init();
  if (!authed) {
    await showAuthView();
  }
}

// ---------------------------------------------------------------- projects / coordinator / health

// Keep the per-project lookups used by badges and the "Open in OpenCode"
// CLI command in sync with whatever project payload we just received.
function rememberProjectLookup(project) {
  if (!project || !project.id) return;
  const id = String(project.id);
  projectNameById[id] = project.name || project.directory || id;
  if (project.directory) projectDirectoryById[id] = project.directory;
}

function fetchProjects(options = {}) {
  const force = options && options.force === true;
  // Ordinary callers share one request. A forced refresh starts a new
  // generation so a response started before a mutation cannot satisfy it.
  if (!force && projectsLoadInFlight) return projectsLoadInFlight;
  const generation = ++projectsLoadGeneration;
  const request = fetchJson("/api/projects")
    .then((data) => {
      if (generation !== projectsLoadGeneration) return null;
      return asArray(data, ["projects"]);
    })
    .finally(() => {
      if (projectsLoadInFlight === request) projectsLoadInFlight = null;
    });
  projectsLoadInFlight = request;
  return request;
}

async function loadProjects(options = {}) {
  const request = fetchProjects(options);
  const generation = projectsLoadGeneration;
  let projects;
  try {
    projects = await request;
  } catch (e) {
    if (generation === projectsLoadGeneration) {
      setMessage("Failed to load projects: " + e.message);
    }
    return;
  }
  // A newer refresh (or a forced post-mutation refresh) supersedes this one.
  if (!projects || generation !== projectsLoadGeneration) return;
  allProjects = projects;
  projectNameById = {};
  projectDirectoryById = {};
  for (const project of projects) rememberProjectLookup(project);
  const list = $("projects-list");
  list.innerHTML = "";
  for (const project of projects) {
    const li = document.createElement("li");
    const btn = document.createElement("button");
    btn.type = "button";
    btn.textContent = project.name || project.directory || project.id;
    btn.dataset.projectId = project.id;
    btn.setAttribute("data-project-id", project.id);
    if (!isAllProjectsView && project.id === currentProjectId) btn.classList.add("active");
    btn.addEventListener("click", () => selectProject(project.id));
    li.appendChild(btn);
    if (project.is_git === false) {
      const badge = document.createElement("span");
      badge.className = "badge warning";
      badge.textContent = "not a git repo";
      li.appendChild(badge);
    }
    list.appendChild(li);
  }
  const allBtn = $("all-projects-btn");
  if (allBtn) allBtn.classList.toggle("active", isAllProjectsView);
  if (!currentProjectId && !isAllProjectsView && projects.length > 0) {
    await selectProject(projects[0].id);
  } else if (currentProjectId && !isAllProjectsView) {
    // Re-mark active after a reload.
    for (const btn of list.querySelectorAll("button")) {
      btn.classList.toggle(
        "active",
        String(btn.dataset.projectId || "") === String(currentProjectId)
      );
    }
  }
}

function setProjectSettingsStatus(text) {
  const el = $("project-settings-status");
  if (el) el.textContent = text || "";
}

function storedProjectSettings(projectId) {
  const project = (allProjects || []).find(
    (entry) => entry && String(entry.id) === String(projectId)
  );
  if (!project) return null;
  const stored = project.settings || {};
  return {
    ...stored,
    ticket_start: project.ticket_start || stored.ticket_start || {},
    landing: project.landing_settings || stored.landing || {},
    review: project.review || project.review_settings || stored.review || {},
    workflow_setup: project.workflow_setup || stored.workflow_setup || {},
  };
}

async function selectProject(projectId) {
  const selectionGeneration = ++projectSelectionGeneration;
  // Stash + clear the OLD project's composer/transcript and invalidate
  // in-flight coordinator-chat loads BEFORE currentProjectId moves.
  beginCoordinatorChatProjectSwitch();
  isAllProjectsView = false;
  boardViewMode = "project";
  const notice = $("all-projects-notice");
  if (notice) notice.hidden = true;
  const allBtn = $("all-projects-btn");
  if (allBtn) allBtn.classList.remove("active");
  currentProjectId = projectId;
  // loadProjects has already fetched and cached this payload. Reuse it for
  // the title/highlight instead of issuing a second project-list request.
  const projects = Array.isArray(allProjects) ? allProjects : [];
  const current = projects.find((p) => p.id === projectId);
  $("board-title").textContent = current
    ? (current.name || "Board") + (current.is_git === false ? " — not a git repo" : "")
    : "Board";
  for (const btn of $("projects-list").querySelectorAll("button")) {
    btn.classList.toggle(
      "active",
      String(btn.dataset.projectId || "") === String(projectId) ||
        (!btn.dataset.projectId && !!current && btn.textContent === current.name)
    );
  }
  // Independent loaders run together; stored settings avoid host discovery.
  // Reuse this exact promise when coordinator-chat settings need the same
  // provider/model payload, avoiding a second sequential request pair.
  const providersModelsPromise = loadProvidersAndModels(projectId);
  await Promise.all([
    loadBoard(projectId),
    loadAgents(projectId),
    providersModelsPromise,
  ]);
  if (selectionGeneration !== projectSelectionGeneration) return;
  if (!coordinatorChatIsCurrent(projectId)) return;
  await Promise.all([
    loadProjectSettings(projectId, { storedOnly: true }),
    loadCoordinatorChat(projectId, providersModelsPromise),
  ]);
}

async function loadProjectAgentsForSettings(projectId) {
  const key = String(projectId);
  if (Array.isArray(agentsByProjectId[key])) return agentsByProjectId[key];
  try {
    const data = await fetchJson(`/api/projects/${projectId}/agents`);
    const agents = asArray(data, ["agents"]);
    agentsByProjectId[key] = agents;
    return agents;
  } catch (e) {
    return [];
  }
}

function populateProjectDefaultAgentSelect(agents, selected) {
  const select = $("project-ticket-default-agent");
  if (!select) return;
  select.innerHTML = "";
  const addOption = (value, label) => {
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = label;
    select.appendChild(opt);
  };
  addOption("build", "build (built-in default)");
  const seen = new Set(["build"]);
  const list = Array.isArray(agents) ? agents : [];
  for (const agent of list) {
    if (!agent) continue;
    const id = agent.id != null ? String(agent.id) : "";
    const slug = agent.slug != null ? String(agent.slug) : "";
    if (!id && !slug) continue;
    if (id === "build" || slug === "build") continue;
    const value = slug || id;
    if (seen.has(value)) continue;
    seen.add(value);
    const name =
      agent.name && String(agent.name) !== value ? " — " + String(agent.name) : "";
    addOption(value, value + name);
  }
  let desired = selected == null ? "" : String(selected).trim();
  if (!desired || desired === "build") {
    select.value = "build";
    return;
  }
  let matched = "";
  if (seen.has(desired)) {
    matched = desired;
  } else {
    const byAlias = list.find((agent) => {
      if (!agent) return false;
      return String(agent.id || "") === desired || String(agent.slug || "") === desired;
    });
    if (byAlias) matched = String(byAlias.slug || byAlias.id || "");
  }
  if (!matched) {
    addOption(desired, desired + " (unavailable)");
    matched = desired;
  }
  select.value = matched || "build";
}

async function loadProjectSettings(projectId, options = {}) {
  const force = options && options.force === true;
  const storedOnly = options && options.storedOnly === true;
  const pid = projectId || currentProjectId;
  if (!pid || (isAllProjectsView && !force)) return;
  let settings = storedOnly ? storedProjectSettings(pid) : null;
  if (!settings) {
    try {
      settings = await fetchJson(`/api/projects/${pid}/settings`);
    } catch (e) {
      if (String(currentProjectId || "") === String(pid)) {
        setProjectSettingsStatus("Failed to load project settings: " + e.message);
      }
      return;
    }
  }
  if (!force && (String(currentProjectId || "") !== String(pid) || isAllProjectsView)) return;
  const agentsForDefault = await loadProjectAgentsForSettings(pid);
  if (!force && (String(currentProjectId || "") !== String(pid) || isAllProjectsView)) return;
  const ticket = (settings && (settings.ticket_start || (settings.settings && settings.settings.ticket_start))) || {};
  const landing = (settings && (settings.landing || (settings.settings && settings.settings.landing))) || {};
  const review = (settings && (settings.review || (settings.settings && settings.settings.review))) || {};
  const setValue = (id, value) => {
    const el = $(id);
    if (el) el.value = value == null ? "" : String(value);
  };
  setValue("project-ticket-worktree", ticket.worktree || "opencode");
  setValue("project-ticket-branch", ticket.branch || "none");
  setValue("project-ticket-branch-template", ticket.branch_template || "board/{card_id8}");
  setValue("project-ticket-prompt", ticket.prompt || "none");
  setValue("project-ticket-auto-finalize", ticket.auto_finalize || "none");
  setValue("project-ticket-commit-message", ticket.commit_message || "");
  setValue("project-ticket-pre-worktree-command", ticket.pre_worktree_command || "");
  setValue("project-ticket-max-in-progress", ticket.max_in_progress == null ? "" : ticket.max_in_progress);
  populateProjectDefaultAgentSelect(agentsForDefault, ticket.default_agent);
  setValue("project-landing-strategy", landing.strategy || "");
  const commands = Array.isArray(landing.test_commands) ? landing.test_commands : [];
  setValue("project-landing-test-commands", commands.join("\n"));
  setValue("project-landing-conflict-policy", landing.conflict_policy || "");
  setValue("project-landing-pre-command", landing.pre_landing_command || "");
  setValue("project-landing-post-command", landing.post_landing_command || "");
  setValue("project-landing-post-prompt", landing.post_landing_prompt || "");
  setValue("project-landing-post-session", landing.post_landing_session || "existing");
  setValue("project-landing-test-workdir", landing.test_working_directory || "");
  setValue("project-landing-custom-command", landing.custom_command || "");
  setValue("project-landing-pr-command", landing.pr_command || "");
  setValue("project-landing-dirty-policy", landing.dirty_main_policy || "block");
  const cleanEl = $("project-landing-require-clean");
  if (cleanEl) cleanEl.checked = landing.require_clean_worktree !== false;
  const aheadEl = $("project-landing-require-ahead");
  if (aheadEl) aheadEl.checked = landing.require_commits_ahead !== false;
  const sendOnFailureEl = $("project-landing-send-on-failure");
  if (sendOnFailureEl) sendOnFailureEl.checked = landing.send_to_agent_on_failure === true;
  setValue("project-review-mode", review.mode || "human");
  setValue("project-review-agent", review.reviewer_agent || review.reviewer_agent_slug || "");
  setValue("project-review-provider", review.reviewer_provider_id || "");
  setValue("project-review-model", review.reviewer_model || "");
  setValue("project-review-variant", review.reviewer_variant || "");
  setValue("project-review-context", review.context || "transcript");
  setValue("project-review-prompt", review.prompt || "");
  setValue("project-review-on-request-changes", review.on_request_changes || review.request_changes || "auto");
  setValue("project-review-max-rounds", review.max_rounds == null ? 3 : review.max_rounds);
  const reviewAutoApprove = $("project-review-auto-approve");
  if (reviewAutoApprove) reviewAutoApprove.checked = review.auto_approve !== false;
  if (!force) {
    const workflowSetup = (settings && settings.workflow_setup) || {};
    const workflowBanner = $("workflow-setup-banner");
    if (workflowBanner) {
      const showWorkflowPrompt = workflowSetup.review_prompt_required === true ||
        (workflowSetup.discovery_pending !== true && workflowSetup.needs_setup === true);
      workflowBanner.hidden = !showWorkflowPrompt;
      workflowBanner.dataset.projectId = pid;
    }
  }
  setProjectSettingsStatus("");
}

async function useWorkflowDefaults() {
  const pid = currentProjectId;
  if (!pid || isAllProjectsView) return;
  try {
    await fetchJson(`/api/projects/${pid}/workflow-setup`, jsonOptions("POST", { use_defaults: true }));
    setProjectSettingsStatus("Using default workflow settings — acknowledgement saved.");
    setMessage("Using default ticket workflow for this project.");
    await loadProjectSettings(pid);
  } catch (e) {
    setProjectSettingsStatus("Failed to acknowledge workflow defaults: " + e.message);
    setMessage("Failed to acknowledge workflow defaults: " + e.message);
  }
}

async function saveProjectSettings(event) {
  event.preventDefault();
  const approvalProjectId = projectSettingsApprovalProjectId;
  const pid = approvalProjectId || currentProjectId;
  if (!pid || (isAllProjectsView && !approvalProjectId)) return;
  const approvalCardId = projectSettingsApprovalCardId;
  const testCommands = ($("project-landing-test-commands")?.value || "")
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean);
  const payload = {
    ticket_start: {
      worktree: $("project-ticket-worktree")?.value || "opencode",
      branch: $("project-ticket-branch")?.value || "none",
      branch_template: ($("project-ticket-branch-template")?.value || "").trim() || "board/{card_id8}",
      prompt: $("project-ticket-prompt")?.value || "none",
      auto_finalize: $("project-ticket-auto-finalize")?.value || "none",
      commit_message: ($("project-ticket-commit-message")?.value || "").trim() || null,
      pre_worktree_command: ($("project-ticket-pre-worktree-command")?.value || "").trim() || null,
      default_agent: $("project-ticket-default-agent")?.value || "build",
      max_in_progress: (() => {
        const raw = ($("project-ticket-max-in-progress")?.value || "").trim();
        if (!raw) return null;
        const parsed = parseInt(raw, 10);
        return Number.isFinite(parsed) && parsed >= 1 ? parsed : null;
      })(),
    },
    landing: {
      strategy: $("project-landing-strategy")?.value || null,
      test_commands: testCommands,
      conflict_policy: ($("project-landing-conflict-policy")?.value || "").trim() || null,
      pre_landing_command: ($("project-landing-pre-command")?.value || "").trim(),
      post_landing_command: ($("project-landing-post-command")?.value || "").trim(),
      post_landing_prompt: ($("project-landing-post-prompt")?.value || "").trim(),
      post_landing_session: $("project-landing-post-session")?.value || "existing",
      test_working_directory: ($("project-landing-test-workdir")?.value || "").trim(),
      custom_command: ($("project-landing-custom-command")?.value || "").trim(),
      pr_command: ($("project-landing-pr-command")?.value || "").trim(),
      dirty_main_policy: $("project-landing-dirty-policy")?.value || "block",
      require_clean_worktree: $("project-landing-require-clean") ? $("project-landing-require-clean").checked : true,
      require_commits_ahead: $("project-landing-require-ahead") ? $("project-landing-require-ahead").checked : true,
      send_to_agent_on_failure: $("project-landing-send-on-failure") ? $("project-landing-send-on-failure").checked : false,
    },
    review: {
      mode: $("project-review-mode")?.value || "human",
      reviewer_agent: ($("project-review-agent")?.value || "").trim() || null,
      reviewer_provider_id: ($("project-review-provider")?.value || "").trim() || null,
      reviewer_model: ($("project-review-model")?.value || "").trim() || null,
      reviewer_variant: ($("project-review-variant")?.value || "").trim() || null,
      context: $("project-review-context")?.value || "transcript",
      prompt: ($("project-review-prompt")?.value || "").trim() || null,
      on_request_changes: $("project-review-on-request-changes")?.value || "auto",
      max_rounds: (() => {
        const raw = $("project-review-max-rounds")?.value;
        const parsed = parseInt(raw, 10);
        return Number.isFinite(parsed) && parsed >= 0 ? parsed : 3;
      })(),
      auto_approve: $("project-review-auto-approve") ? $("project-review-auto-approve").checked : true,
    },
  };
  try {
    await fetchJson(`/api/projects/${pid}/settings`, jsonOptions("PUT", payload));
    await loadProjectSettings(pid, approvalProjectId ? { force: true } : {});
    setProjectSettingsStatus("Project settings saved.");
  } catch (e) {
    setProjectSettingsStatus("Failed to save project settings: " + e.message);
    return;
  }
  if (approvalCardId) {
    projectSettingsApprovalCardId = null;
    projectSettingsApprovalProjectId = null;
    closeProjectSettingsModal();
    await startCardApproval(approvalCardId);
  }
}

async function useProjectSettingsDefaults() {
  if (!projectSettingsApprovalCardId) {
    return useWorkflowDefaults();
  }
  const pid = projectSettingsApprovalProjectId || activeLandingProjectId() || currentProjectId;
  const cardId = projectSettingsApprovalCardId;
  if (!pid) return;
  try {
    await fetchJson(`/api/projects/${pid}/landing-setup`, jsonOptions("POST", { use_defaults: true }));
    setMessage("Using discovered merge defaults for this project — acknowledgement saved.");
  } catch (e) {
    setProjectSettingsStatus("Failed to save merging defaults: " + e.message);
    return;
  }
  projectSettingsApprovalCardId = null;
  projectSettingsApprovalProjectId = null;
  closeProjectSettingsModal();
  await startCardApproval(cardId);
}

async function openProjectSettingsModal(mode = "settings", cardId = null) {
  if (typeof mode !== "string") mode = "settings";
  const modal = $("project-settings-modal");
  if (!modal) return;
  const isApprove = mode === "approve";
  const pid = isApprove ? activeLandingProjectId() : currentProjectId;
  if (!pid || (isAllProjectsView && !isApprove)) {
    setMessage("Select a project first.");
    return;
  }
  const selectionGeneration = projectSelectionGeneration;
  // Opening the editor is the explicit lazy-discovery boundary. Initial
  // project selection uses the stored payload instead of host-file reads.
  if (isApprove) {
    await loadProjectSettings(pid, { force: true });
  } else {
    await loadProjectSettings(pid);
  }
  // Do not open a stale editor after the user changes project or card.
  if (selectionGeneration !== projectSelectionGeneration) return;
  if (
    !isApprove &&
    (isAllProjectsView || String(currentProjectId || "") !== String(pid))
  ) return;
  if (isApprove && String(activeLandingProjectId() || "") !== String(pid)) return;
  projectSettingsApprovalCardId = isApprove ? cardId : null;
  projectSettingsApprovalProjectId = isApprove ? pid : null;
  modal.hidden = false;
  const firstField = $("project-ticket-worktree");
  const title = $("project-settings-title");
  if (firstField) firstField.focus();
  else if (title) title.focus();
  const note = $("project-settings-first-approval-note");
  if (note) {
    if (isApprove) {
      note.hidden = false;
      note.textContent =
        "This is the first approval in this project and no merging configuration or acknowledgement was saved yet. " +
        "Saving these settings (or using the discovered defaults) will approve the card.";
    } else {
      note.hidden = true;
      note.textContent = "";
    }
  }
  if (isApprove) {
    try {
      const data = await fetchJson(`/api/projects/${pid}/landing-setup`);
      const landing = (data && data.landing) || {};
      const setup = (data && data.landing_setup) || {};
      const discovered = (setup && setup.discovered) || {};
      const setValue = (id, value) => {
        const el = $(id);
        if (el) el.value = value == null ? "" : String(value);
      };
      setValue(
        "project-landing-strategy",
        landing.strategy || (discovered.available && discovered.strategy ? discovered.strategy : "")
      );
      const tests =
        Array.isArray(landing.test_commands) && landing.test_commands.length
          ? landing.test_commands
          : discovered.available && Array.isArray(discovered.test_commands)
            ? discovered.test_commands
            : [];
      setValue("project-landing-test-commands", tests.join("\n"));
      setValue(
        "project-landing-conflict-policy",
        landing.conflict_policy ||
          (discovered.available && discovered.conflict_policy ? discovered.conflict_policy : "")
      );
      setValue("project-landing-pre-command", landing.pre_landing_command || "");
      setValue("project-landing-post-command", landing.post_landing_command || "");
      setValue("project-landing-post-prompt", landing.post_landing_prompt || "");
      setValue("project-landing-post-session", landing.post_landing_session || "existing");
      setValue("project-landing-test-workdir", landing.test_working_directory || "");
      setValue("project-landing-custom-command", landing.custom_command || "");
      setValue("project-landing-pr-command", landing.pr_command || "");
      setValue("project-landing-dirty-policy", landing.dirty_main_policy || "block");
      const cleanEl = $("project-landing-require-clean");
      if (cleanEl) {
        cleanEl.checked =
          landing.require_clean_worktree !== undefined ? !!landing.require_clean_worktree : true;
      }
      const aheadEl = $("project-landing-require-ahead");
      if (aheadEl) {
        aheadEl.checked =
          landing.require_commits_ahead !== undefined ? !!landing.require_commits_ahead : true;
      }
      const sendOnFailureEl = $("project-landing-send-on-failure");
      if (sendOnFailureEl) {
        sendOnFailureEl.checked = landing.send_to_agent_on_failure === true;
      }
    } catch (e) {
      // Keep the saved settings already loaded; approval still works with them.
    }
  }
}

function closeProjectSettingsModal() {
  const modal = $("project-settings-modal");
  const wasOpen = !!(modal && !modal.hidden);
  if (modal) modal.hidden = true;
  if (projectSettingsApprovalCardId) {
    const approveBtn = $("drawer-approve-btn");
    if (approveBtn) {
      approveBtn.disabled = false;
      approveBtn.textContent = "Approve";
    }
  }
  projectSettingsApprovalCardId = null;
  projectSettingsApprovalProjectId = null;
  const note = $("project-settings-first-approval-note");
  if (note) note.hidden = true;
  if (wasOpen) {
    const cog = $("project-settings-cog-btn");
    if (cog) cog.focus();
  }
}

function handleProjectSettingsModalKeydown(event) {
  const modal = $("project-settings-modal");
  if (!modal || modal.hidden) return;
  if (event.key === "Escape") {
    event.preventDefault();
    closeProjectSettingsModal();
    return;
  }
  if (event.key !== "Tab") return;
  const focusable = Array.from(
    modal.querySelectorAll(
      'button:not([disabled]), textarea:not([disabled]), input:not([disabled]), select:not([disabled]), a[href], [tabindex]:not([tabindex="-1"])'
    )
  ).filter((el) => !el.hidden && el.offsetParent !== null);
  if (focusable.length === 0) return;
  const first = focusable[0];
  const last = focusable[focusable.length - 1];
  if (event.shiftKey && document.activeElement === first) {
    event.preventDefault();
    last.focus();
  } else if (!event.shiftKey && document.activeElement === last) {
    event.preventDefault();
    first.focus();
  }
}

function projectNameForId(projectId) {
  if (!projectId) return "";
  return projectNameById[String(projectId)] || "";
}

function projectNameForCard(card) {
  if (!card) return "";
  if (card.project_name) return String(card.project_name);
  return projectNameForId(card.project_id) || String(card.project_id || "");
}

async function loadCoordinatorStatus() {
  const el = $("coordinator-status");
  try {
    const status = await fetchJson("/api/coordinator/status");
    if (status && typeof status === "object") {
      el.textContent =
        "Coordinator: " + (status.enabled ? "enabled" : "disabled") +
        " (every " + (status.interval_secs || "?") + "s)" +
        " — ready: " + (status.ready ?? 0) +
        ", in progress: " + (status.in_progress ?? 0) +
        ", blocked: " + (status.blocked ?? 0);
    } else {
      el.textContent = "Coordinator: unknown";
    }
  } catch (e) {
    el.textContent = "Coordinator: unavailable (" + e.message + ")";
  }
}

// ---------------------------------------------------------------- Shared chat shell (parity 2/6)
//
// One chat shell serves coordinator chat and card-session chat. The live
// surfaces in index.html carry the shared `.chat-shell*` markup and are
// rendered through the shared patching renderer below
// (renderChatMessages -> renderSessionTranscript -> patchChatMessageList);
// #chat-shell-template is the canonical markup mountChatShell() clones for
// either surface, with per-surface id maps (COORDINATOR_CHAT_ID_MAP /
// SESSION_CHAT_ID_MAP) rewriting the template's coordinator ids.

let coordinatorChatShell = null;
let sessionChatShell = null;
const COORDINATOR_CHAT_ID_MAP = {};
const SESSION_CHAT_ID_MAP = {
  "coordinator-chat-title": "session-viewer-title",
  "coordinator-chat-status": "session-viewer-status",
  "coordinator-chat-messages": "session-viewer-body",
  "coordinator-chat-activity": "session-chat-activity",
  "coordinator-chat-jump-latest": "session-viewer-jump-latest",
  "coordinator-chat-find-input": "session-viewer-find-input",
  "coordinator-chat-find-prev": "session-viewer-find-prev",
  "coordinator-chat-find-next": "session-viewer-find-next",
  "coordinator-chat-find-count": "session-viewer-find-count",
  "coordinator-chat-form": "session-chat-form",
  "coordinator-chat-input": "session-chat-input",
  "coordinator-chat-shell-mode": "session-chat-shell-mode",
  "coordinator-chat-hint": "session-chat-hint",
  "chat-attach-chips": "session-chat-attach-chips",
  "chat-attach-input": "session-chat-attach-input",
  "coordinator-chat-send-btn": "session-chat-send-btn",
  "coordinator-chat-interrupt-btn": "session-chat-stop-btn",
  "coordinator-chat-clear-btn": "session-viewer-close-btn",
  "coordinator-chat-error": "session-chat-error",
  "coordinator-chat-retry": "session-chat-retry",
};

// Inline chat error + failed-send/load retry state, keyed by surface
// ("coordinator" / "session"). Both live chat surfaces share the same
// role=alert error element and Retry button contract.
const chatFailedRetryBySurface = { coordinator: null, session: null };

function chatErrorElementFor(surface) {
  return surface === "session" ? $("session-chat-error") : $("coordinator-chat-error");
}

function chatRetryElementFor(surface) {
  return surface === "session" ? $("session-chat-retry") : $("coordinator-chat-retry");
}

function setChatError(surface, message) {
  const el = chatErrorElementFor(surface);
  if (!el) return;
  el.textContent = message || "";
  el.hidden = !message;
}

function clearChatError(surface) {
  setChatError(surface, "");
}

// Shared tail for inline chat errors: reveal the role=alert region (callers
// resolve it for their surface) and arm the Retry button.
function showChatRetryPrompt(surface, err, message) {
  setChatError(surface, message);
  if (err) err.setAttribute("role", "alert");
  const retry = chatRetryElementFor(surface);
  if (retry) retry.hidden = false;
}

function showChatFailedSend(surface, failed, errorMessage) {
  const info = failed || {};
  chatFailedRetryBySurface[surface] = {
    kind: "send",
    surface,
    text: String(info.text || ""),
    files: Array.isArray(info.files) ? info.files.slice() : [],
    target: info.target || null,
    cardId: info.cardId || null,
    clearComposer: info.clearComposer !== false,
  };
  showChatRetryPrompt(
    surface,
    chatErrorElementFor(surface),
    String(errorMessage || "Message failed")
  );
}

function showChatLoadError(surface, errorMessage) {
  chatFailedRetryBySurface[surface] = surface === "session"
    ? {
        kind: "load",
        surface,
        cardId: lastSessionCardId || (currentCard && currentCard.id) || null,
      }
    : {
        kind: "load",
        surface,
        projectId: currentProjectId || null,
      };
  showChatRetryPrompt(
    surface,
    chatErrorElementFor(surface),
    String(errorMessage || "Failed to load messages")
  );
}

function clearChatFailedSend(surface) {
  chatFailedRetryBySurface[surface] = null;
  clearChatError(surface);
  const retry = chatRetryElementFor(surface);
  if (retry) retry.hidden = true;
}

async function retryFailedChatSend(surface) {
  const failed = chatFailedRetryBySurface[surface];
  if (!failed) return;
  if (failed.kind === "load") {
    if (surface === "session") {
      if (failed.cardId) await loadSessionMessages(failed.cardId);
    } else if (failed.projectId) {
      await loadCoordinatorChat(failed.projectId);
    }
    return;
  }
  if (surface === "coordinator") {
    const input = $("coordinator-chat-input");
    if (input && input.value.trim() === String(failed.text || "").trim()) {
      input.value = "";
    }
    await sendCoordinatorChatMessage(failed.text, failed.files || [], failed.target);
  } else if (surface === "session") {
    await sendSessionChatWith(
      failed.text,
      failed.files || [],
      failed.cardId,
      failed.clearComposer !== false
    );
  }
}

function wireChatFailedRetryButtons() {
  ["coordinator", "session"].forEach((surface) => {
    const retry = chatRetryElementFor(surface);
    if (!retry) return;
    if (retry.dataset && retry.dataset.chatRetryWired === "1") return;
    if (retry.dataset) retry.dataset.chatRetryWired = "1";
    retry.addEventListener("click", async (event) => {
      if (event && event.preventDefault) event.preventDefault();
      await retryFailedChatSend(surface);
    });
  });
}

// BEGIN chat-stream-pure
// Pure, DOM-free reducer for live per-part chat streaming. It is kept
// deliberately self-contained (no references to globals defined outside
// this block) so tests/stream_logic.rs can extract and exercise it under
// gjs/node without a browser. All functions are plain global declarations
// for that harness.
function chatStreamStateInit(epoch, sessionId) {
  return {
    epoch: String(epoch || ""),
    sessionId: String(sessionId || ""),
    lastSeq: 0,
    maxSeq: 0,
    versions: {},
  };
}

function chatStreamStateForSession(state, sessionId) {
  var target = String(sessionId || "");
  if (
    state &&
    typeof state === "object" &&
    String(state.sessionId || "") === target
  ) {
    return state;
  }
  return chatStreamStateInit("", target);
}

function chatStreamStateObserve(state, event) {
  var current = state || chatStreamStateInit("");
  if (!event || typeof event !== "object") {
    return { kind: "ignore", state: current };
  }
  var seq = Number(event.seq);
  if (!isFinite(seq) || seq <= 0) {
    return { kind: "ignore", state: current };
  }
  if (current.sessionId && event.session_id !== undefined && event.session_id !== null && String(event.session_id) !== "") {
    if (String(event.session_id) !== String(current.sessionId)) {
      return { kind: "ignore", state: current };
    }
  }
  var eventEpoch = String(event.epoch || "");
  if (!current.epoch) {
    var adopted = chatStreamStateInit(eventEpoch, current.sessionId || "");
    adopted.lastSeq = seq - 1;
    adopted.maxSeq = Math.max(0, seq - 1);
    current = adopted;
  } else if (eventEpoch && eventEpoch !== String(current.epoch)) {
    return { kind: "epoch", state: chatStreamStateInit(eventEpoch, current.sessionId || "") };
  }
  if (seq <= current.lastSeq) {
    return { kind: "duplicate", state: current };
  }
  if (seq === current.lastSeq + 1) {
    current.lastSeq = seq;
    current.maxSeq = Math.max(current.maxSeq, seq);
    return { kind: "apply", state: current };
  }
  current.maxSeq = Math.max(current.maxSeq, seq);
  return { kind: "gap", state: current };
}

function chatStreamStateResync(state, maxSeq) {
  var current = state || chatStreamStateInit("");
  var target = Number(maxSeq);
  if (!isFinite(target) || target < 0) target = 0;
  current.lastSeq = Math.max(current.lastSeq, target);
  current.maxSeq = Math.max(current.maxSeq, current.lastSeq);
  return current;
}

function chatStreamCompareVersion(a, b) {
  if (a === undefined || a === null || b === undefined || b === null) {
    return a === b ? 0 : null;
  }
  var na = Number(a);
  var nb = Number(b);
  if (isFinite(na) && isFinite(nb) && String(a) !== "" && String(b) !== "") {
    if (na < nb) return -1;
    if (na > nb) return 1;
    return 0;
  }
  if (String(a) === String(b)) return 0;
  return null;
}

function chatStreamEventKind(event) {
  if (!event || typeof event !== "object") return "";
  if (event.part_type) return String(event.part_type);
  var et = String(event.event_type || "");
  var seg = et.split(".");
  if (seg[0] === "session" && seg[1]) return seg[1];
  if (event.part && event.part.type) return String(event.part.type);
  return "";
}

function chatStreamPartIds(event) {
  var part = event && event.part && typeof event.part === "object" ? event.part : null;
  var messageId = (event && (event.message_id || event.assistantMessageID || event.assistant_message_id)) ||
    (part && (part.messageID || part.messageId || part.message_id)) || "";
  var partId = (event && (event.part_id || event.tool_id || event.toolID || event.toolId)) ||
    (part && part.id) || "";
  if (!partId && event) {
    var kind = chatStreamEventKind(event);
    if (kind === "tool") {
      partId = event.id || "";
    } else if (kind === "text" || kind === "reasoning") {
      var ordinal = event.ordinal !== undefined && event.ordinal !== null ? event.ordinal : 0;
      partId = kind + "-" + ordinal;
    }
  }
  return { messageId: String(messageId || ""), partId: String(partId || "") };
}

function chatStreamAcceptPart(state, event) {
  if (!state || !event) return true;
  if (!state.versions || typeof state.versions !== "object") state.versions = {};
  var ids = chatStreamPartIds(event);
  var key = ids.messageId + "|" + ids.partId;
  var incoming = event.version;
  var hasVersion = incoming !== undefined && incoming !== null;
  if (Object.prototype.hasOwnProperty.call(state.versions, key)) {
    var cmp = chatStreamCompareVersion(incoming, state.versions[key]);
    if (cmp !== null && cmp <= 0) return false;
  }
  if (hasVersion) state.versions[key] = incoming;
  return true;
}

function chatStreamToolStatusOf(event) {
  var byStatus = {
    "tool-pending": "pending",
    "tool-running": "running",
    "tool-completed": "completed",
    "tool-error": "error",
  };
  if (byStatus[String((event && event.status) || "")]) return byStatus[String(event.status)];
  var et = String((event && event.event_type) || "");
  if (et.indexOf("session.tool.success") === 0) return "completed";
  if (et.indexOf("session.tool.failed") === 0) return "error";
  if (et.indexOf("session.tool.called") === 0 || et.indexOf("session.tool.progress") === 0 ||
      et.indexOf("session.tool.durable") === 0) return "running";
  if (et.indexOf("session.tool.input") === 0) return "pending";
  return "";
}

function chatStreamMergePart(messages, event, state) {
  if (!Array.isArray(messages) || !event || typeof event !== "object") return false;
  var ids = chatStreamPartIds(event);
  var messageId = ids.messageId;
  var partId = ids.partId;
  if (messageId === undefined || messageId === null || String(messageId) === "") return false;
  if (partId === undefined || partId === null || String(partId) === "") return false;
  // Validate the payload before mutating anything: status-only events (no
  // part and no delta) must not create an empty message or record a version
  // that could suppress a later real part update.
  var hasPart = !!(event.part && typeof event.part === "object" && !Array.isArray(event.part));
  var hasDelta = typeof event.delta === "string" && !!event.delta;
  var kind = chatStreamEventKind(event);
  var isTool = kind === "tool" || (hasPart && event.part.type === "tool") ||
    String(event.status || "").indexOf("tool-") === 0;
  var hasTextSnapshot = !isTool && typeof event.text === "string";
  var hasToolUpdate = isTool && !hasPart && !hasDelta &&
    (event.input !== undefined || event.content !== undefined || event.output !== undefined ||
     event.error !== undefined || event.metadata !== undefined ||
     event.tool_name !== undefined || event.name !== undefined || event.tool !== undefined);
  if (!hasPart && !hasDelta && !hasTextSnapshot && !hasToolUpdate) return false;
  if (state && !chatStreamAcceptPart(state, event)) return false;
  var messageKey = String(messageId);
  var partKey = String(partId);
  var message = null;
  for (var i = 0; i < messages.length; i += 1) {
    if (messages[i] && String(messages[i].id) === messageKey) {
      message = messages[i];
      break;
    }
  }
  if (!message) {
    message = { id: messageKey, role: "assistant", content: [] };
    messages.push(message);
  }
  if (!Array.isArray(message.content)) message.content = [];
  var index = -1;
  for (var j = 0; j < message.content.length; j += 1) {
    if (message.content[j] && String(message.content[j].id) === partKey) {
      index = j;
      break;
    }
  }
  var part;
  if (hasPart) {
    part = event.part;
    if (part.id === undefined || part.id === null) part.id = partKey;
    // Live reasoning snapshots carry a visible "thinking" status until
    // the reasoning.ended snapshot clears it, so the collapsed block
    // reads as active while it streams and settles when it finishes.
    if (part && String(part.type || "").toLowerCase() === "reasoning") {
      if (String(event.event_type || "").indexOf("session.reasoning.ended") === 0) delete part.status;
      else if (!part.status) part.status = "thinking";
    }
    if (isTool && index >= 0 && message.content[index] && typeof message.content[index] === "object") {
      // Tool lifecycle snapshots are partial (progress/success omit the name
      // and input): merge over the existing part instead of replacing it.
      var existingTool = message.content[index];
      var mergedTool = {};
      for (var ek in existingTool) mergedTool[ek] = existingTool[ek];
      for (var pk in part) mergedTool[pk] = part[pk];
      mergedTool.state = {};
      var existingState = existingTool.state && typeof existingTool.state === "object" ? existingTool.state : {};
      var nextState = part.state && typeof part.state === "object" ? part.state : {};
      for (var sk in existingState) mergedTool.state[sk] = existingState[sk];
      for (var nk in nextState) mergedTool.state[nk] = nextState[nk];
      part = mergedTool;
    }
  } else if (isTool && hasDelta) {
    var toolName = event.tool_name || event.name || event.tool || "tool";
    if (index >= 0) {
      part = message.content[index];
      if (!part.state || typeof part.state !== "object") part.state = { status: "pending", input: "" };
      if (typeof part.state.input === "string") part.state.input += event.delta;
      else if (part.state.input === undefined || part.state.input === null) part.state.input = event.delta;
      else part.state.raw = (typeof part.state.raw === "string" ? part.state.raw : "") + event.delta;
      if (!part.state.status) part.state.status = chatStreamToolStatusOf(event) || "pending";
    } else {
      part = {
        id: partKey,
        messageID: messageKey,
        type: "tool",
        tool: toolName,
        name: toolName,
        state: { status: chatStreamToolStatusOf(event) || "pending", input: event.delta },
      };
    }
  } else if (isTool && hasToolUpdate) {
    var patch = {
      id: partKey,
      messageID: messageKey,
      type: "tool",
      tool: event.tool_name || event.name || event.tool || "tool",
      name: event.tool_name || event.name || event.tool || "tool",
      state: { status: chatStreamToolStatusOf(event) || "running" },
    };
    if (event.input !== undefined) patch.state.input = event.input;
    if (event.content !== undefined) patch.state.content = event.content;
    if (event.output !== undefined) patch.state.output = event.output;
    else if (Array.isArray(event.content)) {
      patch.state.output = event.content.map(function (c) {
        return c && typeof c.text === "string" ? c.text : "";
      }).join("\n");
    }
    if (event.error !== undefined) patch.state.error = event.error;
    if (event.metadata !== undefined) patch.state.metadata = event.metadata;
    if (index >= 0) {
      var existingPatch = message.content[index];
      part = {};
      for (var epk in existingPatch) part[epk] = existingPatch[epk];
      for (var ppk in patch) part[ppk] = patch[ppk];
      part.state = {};
      var existingPatchState = existingPatch.state && typeof existingPatch.state === "object" ? existingPatch.state : {};
      for (var ps in existingPatchState) part.state[ps] = existingPatchState[ps];
      for (var ns in patch.state) part.state[ns] = patch.state[ns];
    } else {
      part = patch;
    }
  } else if (hasTextSnapshot) {
    part = {
      id: partKey,
      messageID: messageKey,
      type: kind === "reasoning" ? "reasoning" : "text",
      text: event.text,
    };
    if (kind === "reasoning" &&
        String(event.event_type || "").indexOf("session.reasoning.ended") !== 0) {
      part.status = "thinking";
    }
  } else {
    var partType = kind || event.part_type || "text";
    if (index >= 0) {
      part = message.content[index];
      part.text = (typeof part.text === "string" ? part.text : "") + event.delta;
    } else {
      part = {
        id: partKey,
        messageID: messageKey,
        type: partType,
        text: event.delta,
      };
    }
    if (String(partType).toLowerCase() === "reasoning") {
      if (String(event.event_type || "").indexOf("session.reasoning.ended") === 0) delete part.status;
      else part.status = "thinking";
    }
  }
  if (index >= 0) message.content[index] = part;
  else message.content.push(part);
  return true;
}

function chatStreamEventRunning(event) {
  if (!event || typeof event !== "object") return false;
  var et = String(event.event_type || "");
  if (et === "session.execution.succeeded" || et === "session.execution.failed" ||
      et === "session.execution.interrupted" || et === "session.idle") return false;
  if (et.indexOf("session.step.") === 0 &&
      (et.slice(-7) === ".failed" || et.slice(-6) === ".error")) return false;
  var status = String(event.status || "");
  if (status === "idle" || status === "step-error" ||
      status === "error" || status === "failed") return false;
  if (status) return true;
  return et.indexOf("session.execution.started") === 0 ||
    et.indexOf("session.step.") === 0 ||
    et.indexOf("session.text.") === 0 ||
    et.indexOf("session.reasoning.") === 0 ||
    et.indexOf("session.retry") === 0 ||
    et.indexOf("session.reconnect") === 0 ||
    et.indexOf("session.tool.") === 0;
}

function chatStreamActivityKind(event) {
  if (!event || typeof event !== "object") return "idle";
  var status = String(event.status || "").toLowerCase();
  var et = String(event.event_type || "").toLowerCase();
  if (status === "waiting-permission" || et.indexOf("permission") !== -1) return "waiting-permission";
  if (status === "waiting-answer" || et.indexOf("question") !== -1) return "waiting-answer";
  if (status === "reconnecting" || et.indexOf("reconnect") !== -1) return "reconnecting";
  if (status === "retrying" || et.indexOf("retry") !== -1) return "retrying";
  if (status === "refreshing" || status === "resyncing" || status === "resync" ||
      et.indexOf("resync") !== -1 || et.indexOf("refresh") !== -1) return "refreshing";
  if (status === "queued" || status === "queue") return "queued";
  if (status === "waiting" || status === "waiting-model" || status === "waiting-for-model") return "waiting-model";
  if (status === "tool-pending" || status === "tool-running" ||
      status === "tool-completed" || status === "tool-error") return status;
  if (et.indexOf("session.tool.") === 0) {
    var toolStatus = chatStreamToolStatusOf(event);
    return toolStatus ? "tool-" + toolStatus : "tool-running";
  }
  if (status === "step-error" || status === "error" || status === "failed" ||
      (et.indexOf("session.step.") === 0 &&
       (et.slice(-7) === ".failed" || et.slice(-6) === ".error"))) return "step-error";
  if (status === "thinking" || et.indexOf("session.reasoning.") === 0) return "thinking";
  if (status === "responding" || et.indexOf("session.text.") === 0) return "responding";
  if (et === "session.execution.started") return "waiting-model";
  if (status === "running" || et.indexOf("session.step.") === 0 ||
      et.indexOf("session.execution.started") === 0) return "running";
  return status ? status : "idle";
}

function chatStreamStepLabel(event) {
  if (!event || typeof event !== "object") return "";
  var part = event.part && typeof event.part === "object" ? event.part : null;
  var tool = event.tool_name || event.name || event.tool ||
    (part && (part.tool || part.name)) || "tool";
  var effectiveStatus = chatStreamActivityKind(event);
  switch (effectiveStatus) {
    case "waiting-model": return "Waiting for model…";
    case "thinking": return "Thinking…";
    case "responding": return "Responding…";
    case "tool-pending": return "Preparing " + tool + "…";
    case "tool-running": return "Running " + tool + "…";
    case "tool-completed": return tool + " finished";
    case "tool-error": return tool + " failed";
    case "step-error": return "Step failed";
    case "waiting-permission": return "Waiting for permission";
    case "waiting-answer": return "Waiting for your answer";
    case "queued": return "Queued…";
    case "refreshing": return "Refreshing transcript…";
    case "reconnecting": return "Reconnecting…";
    case "retrying": return "Retrying…";
    case "running": return "Working…";
    default: return "";
  }
}

// Activity labels are the step labels: one vocabulary for the status
// pill, the in-transcript activity indicator and the typing bubble.
function chatStreamActivityLabel(event) {
  return chatStreamStepLabel(event);
}

function formatChatElapsedMs(ms) {
  var n = Number(ms);
  if (!isFinite(n) || n < 0) return "";
  var totalSeconds = Math.floor(n / 1000);
  if (totalSeconds < 60) return totalSeconds + "s";
  var minutes = Math.floor(totalSeconds / 60);
  var seconds = totalSeconds - minutes * 60;
  return minutes + "m " + (seconds < 10 ? "0" : "") + seconds + "s";
}

function chatActivityElapsedLabel(startMs, nowMs) {
  return formatChatElapsedMs(Number(nowMs) - Number(startMs));
}

// A turn is only "stalled-looking" when no real stream activity has
// arrived for a while; the indicator then says so explicitly instead of
// sitting on a stale step label.
function chatActivityIsStalled(lastActivityAt, nowMs, thresholdMs) {
  var last = Number(lastActivityAt);
  var now = Number(nowMs);
  var threshold = Number(thresholdMs);
  if (!isFinite(threshold) || threshold <= 0) threshold = 20000;
  if (!isFinite(last) || last <= 0 || !isFinite(now)) return false;
  return now - last >= threshold;
}

function chatActivityLabelFromParts(parts) {
  if (!Array.isArray(parts)) return "";
  var lastReasoning = null;
  var lastText = null;
  for (var i = 0; i < parts.length; i += 1) {
    var part = parts[i];
    if (!part || typeof part !== "object") continue;
    var type = String(part.type || "").toLowerCase();
    if (type === "tool") {
      var toolStatus = String((part.state && part.state.status) || part.status || "").toLowerCase();
      var toolName = part.tool || part.name || "tool";
      if (toolStatus === "running" || toolStatus === "pending" || toolStatus === "streaming" || toolStatus === "") {
        return (toolStatus === "pending" ? "Preparing " : "Running ") + toolName + "…";
      }
      if (toolStatus === "error") return toolName + " failed";
    } else if (type === "reasoning") {
      lastReasoning = part;
    } else if (type === "text") {
      lastText = part;
    }
  }
  if (lastReasoning) {
    var rStatus = String(lastReasoning.status || (lastReasoning.state && lastReasoning.state.status) || "").toLowerCase();
    var rTime = lastReasoning.time && typeof lastReasoning.time === "object" ? lastReasoning.time : {};
    var rFinished = rTime.end !== undefined || rTime.completed !== undefined;
    if (rStatus === "thinking" || (!rFinished && rStatus !== "completed")) return "Thinking…";
  }
  if (lastText) return "Responding…";
  if (lastReasoning) return "Thinking…";
  return "Working…";
}

function chatStreamMatchesSession(event, sessionId) {
  if (!event || !sessionId) return false;
  var id = event.session_id;
  if (id === undefined || id === null) return false;
  var target = String(sessionId);
  if (target === "") return false;
  return String(id) === target;
}

function chatStreamStopDisabled(opts) {
  var options = opts || {};
  return !!options.sendInFlight && !options.running;
}

function chatStreamFallbackDelayMs() {
  return 30000;
}

function chatStreamResyncKind(kind) {
  return kind === "gap" || kind === "epoch";
}
// END chat-stream-pure

// BEGIN chat-pagination-pure
// Pure, DOM-free helpers for paginated chat transcripts. Kept
// self-contained (no references to globals outside this block) so
// tests/chat_pagination_ui.rs can extract and exercise them under
// node/gjs without a browser.
function chatPageNextCursor(payload) {
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) return null;
  var cursor = payload.cursor;
  if (!cursor || typeof cursor !== "object") return null;
  var next = cursor.next;
  return typeof next === "string" && next ? next : null;
}

// Merge an older page into the live transcript: dedupe by message id and
// return chronological order (ascending time.created), regardless of the
// order the pages arrived in.
function mergeOlderTranscriptMessages(existing, older) {
  var merged = [];
  var seen = Object.create(null);
  function append(list) {
    if (!Array.isArray(list)) return;
    for (var i = 0; i < list.length; i++) {
      var msg = list[i];
      if (!msg || typeof msg !== "object") continue;
      var id = msg.id !== undefined && msg.id !== null ? String(msg.id) : "";
      if (id) {
        if (seen[id]) continue;
        seen[id] = true;
      }
      merged.push(msg);
    }
  }
  append(older);
  append(existing);
  merged.sort(function (a, b) {
    var aCreated = a && a.time ? Number(a.time.created) : NaN;
    var bCreated = b && b.time ? Number(b.time.created) : NaN;
    if (!isFinite(aCreated)) aCreated = 0;
    if (!isFinite(bCreated)) bCreated = 0;
    return aCreated - bCreated;
  });
  return merged;
}

// Scroll anchor after prepending: keep the previously visible content in
// place by shifting scrollTop by however much the content grew.
function prependScrollTop(prevTop, prevHeight, nextHeight) {
  var top = Number(prevTop) || 0;
  var grew = (Number(nextHeight) || 0) - (Number(prevHeight) || 0);
  return Math.max(0, top + grew);
}
// END chat-pagination-pure

// ------------------------------------------------- transcript pagination
// Wiring around the pure helpers above: both chat surfaces remember their
// next cursor, load the older page when scrolled near the top, merge it into
// the live transcript and restore the scroll anchor.

const CHAT_OLDER_PAGE_LIMIT = 50;
const CHAT_LOAD_OLDER_THRESHOLD_PX = 48;

// Bind a scroll-near-top loader to one transcript element (idempotent: the
// element is bound once even though load paths call this on every reload).
function bindLoadOlderOnScroll(el, onLoadOlder) {
  if (!el || !el.addEventListener) return;
  if (el.dataset && el.dataset.chatOlderBound === "1") return;
  if (el.dataset) el.dataset.chatOlderBound = "1";
  el.addEventListener("scroll", function () {
    if (el.scrollTop > CHAT_LOAD_OLDER_THRESHOLD_PX) return;
    onLoadOlder();
  });
}

// A transcript payload's message array (legacy bare arrays included).
function transcriptPageMessages(payload) {
  return Array.isArray(payload) ? payload : asArray(payload, ["messages", "data"]);
}

// ----------------------------------------------------- live chat streaming
// Wiring around the pure reducer above: WS `session_event` messages drive
// incremental per-part merges into the card-session and coordinator-chat
// transcripts; full refetches stay as a slow fallback and on gap/epoch.

// Clear the cached live stream state for one surface ("session",
// "coordinator" or "all"). Called when a session chat tab closes and when
// the coordinator-chat project switches so no transcript from one card or
// project can leak into another.
function resetChatStreamCaches(surface) {
  const scope = surface || "all";
  if (scope === "session" || scope === "all") {
    sessionLoadGeneration += 1;
    sessionTranscriptMessages = [];
    sessionStreamState = chatStreamStateInit("");
    sessionChatNextCursor = null;
    sessionChatCursorUrl = null;
    sessionChatLoadingOlder = false;
    updateChatActivity("session", { running: false });
  }
  if (scope === "coordinator" || scope === "all") {
    coordinatorTranscriptMessages = [];
    coordinatorStreamState = chatStreamStateInit("");
    coordinatorUpstreamSessionId = "";
    coordinatorChatNextCursor = null;
    coordinatorChatLoadingOlder = false;
    updateChatActivity("coordinator", { running: false });
  }
}

// Reconnect hygiene: after a WS drop the missed events are unrecoverable,
// so a reconnect does one full refetch of whichever chat surfaces are
// open. The first connect is unchanged (nothing to resync yet).
function resyncOpenChatSurfaces() {
  const viewer = $("session-viewer");
  if (viewer && !viewer.hidden) {
    if (viewedSessionId && !viewedSessionCardId) {
      openSessionById(viewedSessionId).catch(() => {});
    } else if (lastSessionCardId) {
      loadSessionMessages(lastSessionCardId).catch(() => {});
    }
  }
  if (currentProjectId && !isAllProjectsView) {
    loadCoordinatorChat(currentProjectId).catch(() => {});
  }
}

function handleStreamReset() {
  resetChatStreamCaches("all");
  resyncOpenChatSurfaces();
}

// Transcript reload race guard: a full fetch is requested at load start
// but a live session_event can arrive (and merge into the previous
// transcript array) while that fetch is in flight. Replacing the array
// with the stale snapshot would erase the live part/message, and
// resyncing the reducer to the current maxSeq would mark the event as
// already reflected by the snapshot. Capture the stream watermark (and
// a baseline snapshot of the parts present at load start) so that, on
// resolve, only the messages/parts that actually changed during the
// await are upserted onto the fetched snapshot, and lastSeq is only
// advanced to the watermark the snapshot was requested at.
function captureChatStreamWatermark(messages, state) {
  const st = state || {};
  let baseline = [];
  if (Array.isArray(messages)) {
    try {
      baseline = JSON.parse(JSON.stringify(messages));
    } catch (e) {
      baseline = messages.slice();
    }
  }
  return {
    epoch: String(st.epoch || ""),
    lastSeq: Number(st.lastSeq) || 0,
    maxSeq: Number(st.maxSeq) || 0,
    baseline,
  };
}

function cloneTranscriptRow(row) {
  try {
    return JSON.parse(JSON.stringify(row));
  } catch (e) {
    return row;
  }
}

function transcriptMessageParts(message) {
  if (!message) return [];
  if (Array.isArray(message.content)) return message.content;
  if (Array.isArray(message.parts)) return message.parts;
  return [];
}

function transcriptPartKey(messageId, partId) {
  return String(messageId) + "|" + String(partId);
}

// JSON fingerprint of a part, or null when it cannot be serialised
// (callers treat that as unchanged rather than clobbering the snapshot).
function transcriptPartFingerprint(part) {
  try {
    return JSON.stringify(part);
  } catch (e) {
    return null;
  }
}

function transcriptPartFingerprints(messages) {
  const fingerprints = new Map();
  (Array.isArray(messages) ? messages : []).forEach((message) => {
    if (!message) return;
    transcriptMessageParts(message).forEach((part) => {
      if (!part || part.id === undefined || part.id === null) return;
      let fingerprint = transcriptPartFingerprint(part);
      // Keep the id-only fingerprint for an unserialisable part.
      if (fingerprint === null) fingerprint = String(part.id);
      fingerprints.set(transcriptPartKey(message.id, part.id), fingerprint);
    });
  });
  return fingerprints;
}

// Upsert the parts of `liveMessage` that changed (or are new) relative
// to the baseline fingerprints onto `fetchedMessage` (creating its
// content array when needed), matching by message/part id so a part
// already present in the snapshot is replaced, never duplicated.
function upsertChangedTranscriptParts(fetchedMessage, liveMessage, baselineFingerprints) {
  const parts = transcriptMessageParts(liveMessage);
  if (!Array.isArray(fetchedMessage.content)) {
    fetchedMessage.content = transcriptMessageParts(fetchedMessage);
  }
  const target = fetchedMessage.content;
  for (const part of parts) {
    if (!part || part.id === undefined || part.id === null) continue;
    const key = transcriptPartKey(liveMessage.id, part.id);
    const fingerprint = transcriptPartFingerprint(part);
    if (fingerprint === null) continue;
    if (baselineFingerprints.has(key) && baselineFingerprints.get(key) === fingerprint) {
      continue;
    }
    const index = target.findIndex(
      (existing) => existing && String(existing.id) === String(part.id)
    );
    if (index >= 0) target[index] = cloneTranscriptRow(part);
    else target.push(cloneTranscriptRow(part));
  }
}

// Merge live arrivals that landed during a transcript fetch onto the
// fetched snapshot (in place). Returns whether the stream advanced past
// the watermark and whether the epoch changed (in which case the
// previous epoch's rows must not be resurrected onto the snapshot).
function mergeChatLiveArrivals(fetched, liveMessages, watermark, state) {
  const result = { liveAdvanced: false, epochChanged: false };
  if (!watermark || !Array.isArray(fetched)) return result;
  const currentEpoch = String((state && state.epoch) || "");
  result.epochChanged = !!(
    watermark.epoch && currentEpoch && watermark.epoch !== currentEpoch
  );
  const currentLastSeq = Number(state && state.lastSeq) || 0;
  const currentMaxSeq = Number(state && state.maxSeq) || 0;
  result.liveAdvanced =
    result.epochChanged ||
    currentLastSeq > watermark.lastSeq ||
    currentMaxSeq > watermark.maxSeq;
  if (result.epochChanged || !result.liveAdvanced) return result;
  if (!Array.isArray(liveMessages)) return result;
  const baselineFingerprints = transcriptPartFingerprints(watermark.baseline);
  const baselineIds = new Set(
    (watermark.baseline || [])
      .filter((message) => message && message.id !== undefined && message.id !== null)
      .map((message) => String(message.id))
  );
  const fetchedById = new Map();
  fetched.forEach((message) => {
    if (message && message.id !== undefined && message.id !== null) {
      fetchedById.set(String(message.id), message);
    }
  });
  // New live-only arrivals (which carry no `time.created` from the stream
  // reducer) belong right after the last baseline message present in the
  // fetched snapshot, not appended after newer fetched messages that would
  // reorder the transcript. With no baseline message in the snapshot keep
  // the historical append behaviour.
  let liveInsertAt = fetched.length;
  for (let index = fetched.length - 1; index >= 0; index -= 1) {
    const message = fetched[index];
    if (
      message &&
      message.id !== undefined &&
      message.id !== null &&
      baselineIds.has(String(message.id))
    ) {
      liveInsertAt = index + 1;
      break;
    }
  }
  for (const liveMessage of liveMessages) {
    if (!liveMessage || liveMessage.id === undefined || liveMessage.id === null) continue;
    const messageId = String(liveMessage.id);
    const isLocalPending =
      messageId.startsWith("optimistic-") ||
      !!liveMessage.optimistic ||
      !!liveMessage.pending ||
      !!liveMessage.local;
    let fetchedMessage = fetchedById.get(messageId) || null;
    if (!baselineIds.has(messageId)) {
      // Arrived wholesale during the fetch: keep it unless the snapshot
      // already carries the message, in which case upsert its parts.
      if (!fetchedMessage) {
        const copy = cloneTranscriptRow(liveMessage);
        fetched.splice(liveInsertAt, 0, copy);
        liveInsertAt += 1;
        fetchedById.set(messageId, copy);
      } else {
        upsertChangedTranscriptParts(
          fetchedMessage,
          liveMessage,
          new Map()
        );
      }
      continue;
    }
    if (isLocalPending && !fetchedMessage) {
      const copy = cloneTranscriptRow(liveMessage);
      fetched.push(copy);
      fetchedById.set(messageId, copy);
      continue;
    }
    if (!fetchedMessage) {
      // Existed at load start but the snapshot dropped it: only parts
      // changed during the fetch may come back, under a fresh shell.
      fetchedMessage = {
        id: liveMessage.id,
        role: liveMessage.role || "assistant",
        content: [],
      };
      const before = fetchedMessage.content.length;
      upsertChangedTranscriptParts(fetchedMessage, liveMessage, baselineFingerprints);
      if (fetchedMessage.content.length > before) {
        fetched.push(fetchedMessage);
        fetchedById.set(messageId, fetchedMessage);
      }
      continue;
    }
    upsertChangedTranscriptParts(fetchedMessage, liveMessage, baselineFingerprints);
  }
  return result;
}

// Resync after a load: when live events arrived during the fetch, the
// snapshot only reflects the stream up to the captured watermark, so
// rewind lastSeq to that watermark (keeping maxSeq) instead of marking
// the during-fetch events covered — the next event past them then gaps
// and triggers an authoritative refetch. With no arrivals the full
// fetch reconciles up to the highest seq seen, as before.
function resyncChatStreamAfterLoad(state, watermark, arrivals) {
  if (!arrivals || arrivals.epochChanged || !watermark) return state;
  if (arrivals.liveAdvanced) {
    const resynced = chatStreamStateResync(state, watermark.lastSeq);
    resynced.lastSeq = watermark.lastSeq;
    return resynced;
  }
  return chatStreamStateResync(state, state ? state.maxSeq : 0);
}

function scheduleSessionGatesRefresh(cardId) {
  if (!cardId) return;
  if (sessionGatesRefreshTimer) clearTimeout(sessionGatesRefreshTimer);
  const expectedGeneration = sessionLoadGeneration;
  sessionGatesRefreshTimer = setTimeout(async () => {
    sessionGatesRefreshTimer = null;
    const viewer = $("session-viewer");
    if (!viewer || viewer.hidden) return;
    if (expectedGeneration !== sessionLoadGeneration) return;
    const cardForHeader =
      currentCard && String(currentCard.id) === String(cardId) ? currentCard : null;
    await loadSessionGates(cardId, cardForHeader, expectedGeneration).catch(() => {});
  }, 250);
}

// ---------------------------------------------------------------- live activity indicator
// One visible, animated indicator per chat surface (transcript/status
// area) so a thinking/tool-running/refreshing/reconnecting turn never
// looks stalled: the current step label plus an elapsed clock and a
// last-activity hint that ticks every second while work is in flight.
function chatActivityStateFor(surface) {
  return surface === "session" ? sessionChatActivityState : coordinatorChatActivityState;
}

function chatActivityElementFor(surface) {
  // Each surface renders exactly one status/activity row: the shared
  // .chat-activity-indicator element. The legacy uppercase
  // #session-streaming-indicator banner and the #session-chat-typing row
  // were removed so the session chat never shows two rows for one state.
  return surface === "session" ? $("session-chat-activity") : $("coordinator-chat-activity");
}

function chatActivityKindFromLabel(label) {
  const text = String(label || "");
  if (text.indexOf("Waiting for permission") === 0) return "waiting-permission";
  if (text.indexOf("Waiting for your answer") === 0) return "waiting-answer";
  if (text.indexOf("Reconnecting") === 0) return "reconnecting";
  if (text.indexOf("Refreshing") === 0 || text.indexOf("Resync") === 0) return "refreshing";
  if (text.indexOf("Retrying") === 0) return "retrying";
  if (text.indexOf("Queued") === 0) return "queued";
  if (text.indexOf("Waiting for model") === 0) return "waiting-model";
  if (text.indexOf("Step failed") === 0) return "step-error";
  if (text.indexOf("Thinking") === 0) return "thinking";
  if (text.indexOf("Responding") === 0) return "responding";
  if (text.indexOf("Running ") === 0 || text.indexOf("Preparing ") === 0) return "tool-running";
  if (text.indexOf("Working") === 0) return "running";
  return "";
}

function chatActivityText(state, now) {
  const label = state.label || "Working…";
  const elapsed = state.startedAt ? formatChatElapsedMs(now - state.startedAt) : "";
  if (chatActivityIsStalled(state.lastActivityAt, now)) {
    const idleFor = formatChatElapsedMs(now - state.lastActivityAt);
    return label + (idleFor ? " · no activity for " + idleFor : "") + (elapsed ? " · " + elapsed + " elapsed" : "");
  }
  return label + (elapsed ? " · " + elapsed + " elapsed" : "");
}

function renderChatActivityIndicator(surface, now) {
  const state = chatActivityStateFor(surface);
  const at = now || Date.now();
  const el = chatActivityElementFor(surface);
  if (el) {
    el.hidden = !state.active;
    const base = surface === "session"
      ? "chat-activity-indicator session-chat-activity"
      : "chat-activity-indicator coordinator-chat-activity";
    const kind = state.kind || chatActivityKindFromLabel(state.label);
    const waiting = kind === "waiting-permission" || kind === "waiting-answer" || kind === "waiting-model";
    const stalled = state.active && chatActivityIsStalled(state.lastActivityAt, at);
    el.className = base +
      (state.active ? " is-running" : "") +
      (waiting ? " is-waiting" : "") +
      (kind === "reconnecting" || kind === "retrying" ? " is-reconnecting" : "") +
      (kind === "refreshing" ? " is-refreshing" : "") +
      (stalled ? " is-stalled" : "");
    if (kind) el.dataset.activityKind = kind;
    if (state.active) el.textContent = chatActivityText(state, at);
    el.setAttribute("aria-live", "polite");
  }
  if (surface !== "session" && state.active) {
    const typing = document.querySelector(".coordinator-chat-typing");
    const typingText = typing ? String(typing.textContent || "") : "";
    // Keep a legacy partial-reply bubble's text; only tick the bubble
    // when it is carrying an activity label.
    if (typing && (/^(Coordinator is thinking|Thinking|Working|Responding|Waiting|Running|Preparing|Reconnecting|Refreshing|Retrying)/.test(typingText) || typingText.indexOf("elapsed") !== -1)) {
      typing.textContent = chatActivityText(state, at);
    }
  }
  return state;
}

function startChatActivityTicker() {
  if (chatActivityTicker) return;
  chatActivityTicker = setInterval(tickChatActivityIndicators, 1000);
}

function stopChatActivityTicker() {
  if (!chatActivityTicker) return;
  clearInterval(chatActivityTicker);
  chatActivityTicker = null;
}

function cloneSessionChatActivityState(state) {
  const s = state && typeof state === "object" ? state : {};
  return {
    active: !!s.active,
    kind: s.kind || "",
    label: s.label || "",
    startedAt: Number(s.startedAt) || 0,
    lastActivityAt: Number(s.lastActivityAt) || 0,
    reconnectOnly: !!s.reconnectOnly,
  };
}

// Keep the single shared ticker alive only while an activity indicator is
// actually active, so switching to an idle tab stops the leaked interval.
function syncChatActivityTickerState() {
  if (coordinatorChatActivityState.active || sessionChatActivityState.active) {
    startChatActivityTicker();
  } else {
    stopChatActivityTicker();
  }
}

function restoreSessionChatActivityForTab(tab) {
  const saved =
    tab && tab.kind === "session" && tab.activityState
      ? tab.activityState
      : null;
  sessionChatActivityState = cloneSessionChatActivityState(saved);
  renderChatActivityIndicator("session");
  syncChatActivityTickerState();
}

function tickChatActivityIndicators() {
  const now = Date.now();
  renderChatActivityIndicator("coordinator", now);
  renderChatActivityIndicator("session", now);
  if (!coordinatorChatActivityState.active && !sessionChatActivityState.active) {
    stopChatActivityTicker();
  }
}

function updateChatActivity(surface, opts) {
  const options = opts || {};
  const state = chatActivityStateFor(surface);
  const now = Date.now();
  const running = options.running !== undefined
    ? !!options.running
    : (!!options.label || state.active);
  if (!running) {
    state.active = false;
    state.kind = "";
    state.label = "";
    state.startedAt = 0;
    state.lastActivityAt = 0;
    state.reconnectOnly = false;
    renderChatActivityIndicator(surface, now);
    if (!coordinatorChatActivityState.active && !sessionChatActivityState.active) stopChatActivityTicker();
    return state;
  }
  if (!state.active) {
    state.active = true;
    state.startedAt = Number(options.startedAt) || now;
    state.lastActivityAt = now;
  }
  if (options.label) state.label = String(options.label);
  else if (!state.label) state.label = "Waiting for model…";
  if (options.kind) state.kind = String(options.kind);
  else state.kind = chatActivityKindFromLabel(state.label);
  if (state.kind !== "reconnecting") state.reconnectOnly = false;
  // Real stream/send activity touches lastActivityAt; ticker and
  // reconnect/refresh relabels pass touch:false so a genuine stall
  // (no events for a while) is labelled as stalled instead of hidden.
  if (options.touch !== false) state.lastActivityAt = now;
  startChatActivityTicker();
  renderChatActivityIndicator(surface, now);
  return state;
}

function setChatActivityIndicator(surface, opts) {
  return updateChatActivity(surface, opts);
}

function noteChatStreamActivity(surface, event) {
  const label = chatStreamStepLabel(event);
  return updateChatActivity(surface, {
    running: chatStreamEventRunning(event) || !!label,
    label,
    kind: chatStreamActivityKind(event),
  });
}

// Reconnect/resync announces on both surfaces (idle or busy) so the live
// activity region reflects the connection state; busy surfaces later
// transition to "Refreshing transcript…" on Live, idle ones return to idle.
function setChatConnectionActivity(label, kind) {
  ["coordinator", "session"].forEach((surface) => {
    const state = chatActivityStateFor(surface);
    // An outage announces repeatedly (socket close, scheduled retry, connect):
    // keep the first classification so a busy surface is never downgraded to
    // reconnect-only and hidden when the socket comes back.
    const alreadyReconnecting = state.active && state.kind === "reconnecting";
    const wasBusy = state.active && !alreadyReconnecting;
    const updated = updateChatActivity(surface, { running: true, label, kind, touch: false });
    if (kind === "reconnecting" && !alreadyReconnecting) updated.reconnectOnly = !wasBusy;
  });
}

function handleSessionStreamEvent(data) {
  if (!data || data.type !== "session_event") return;
  // Inbox events have no transcript part: they only change the
  // server-backed queue, so refresh the coordinator inbox and never feed
  // them to the part reducer. They still consume a per-session seq, so
  // the reducer observes/drains them when they match a viewed session
  // (otherwise the next real part event would look like a gap).
  const isInboxEvent =
    String(data.event_type || "").indexOf("session.inbox.") === 0;
  if (isInboxEvent) handleCoordinatorInboxEvent(data);
  // Route live part updates into every matching background session tab's
  // own state so switching back to it shows the current transcript even
  // while another tab is active.
  const activeTabForStream = chatTabsActive(chatTabsState);
  const activeSessionTabVisible =
    !!activeTabForStream &&
    activeTabForStream.kind === "session" &&
    !!($("session-viewer") && !$("session-viewer").hidden);
  const streamTabs =
    chatTabsState && Array.isArray(chatTabsState.tabs) ? chatTabsState.tabs : [];
  for (const tab of streamTabs) {
    if (!tab || tab.kind !== "session") continue;
    if (activeSessionTabVisible && tab === activeTabForStream) continue;
    const tabSessionId = String(tab.viewedSessionId || tab.sessionId || "");
    if (!tabSessionId || !chatStreamMatchesSession(data, tabSessionId)) continue;
    tab.streamState = chatStreamStateForSession(tab.streamState, tabSessionId);
    const observedTab = chatStreamStateObserve(tab.streamState, data);
    tab.streamState = observedTab.state;
    if (observedTab.kind === "apply" && !isInboxEvent) {
      if (!Array.isArray(tab.messages)) tab.messages = [];
      chatStreamMergePart(tab.messages, data, tab.streamState);
      tab.sessionRunning = chatStreamEventRunning(data);
      tab.statusText = chatStreamStepLabel(data);
    }
    if (chatStreamResyncKind(observedTab.kind)) tab.needsRefresh = true;
  }
  // Card session surface: only the active session tab, and only for the
  // exact session id it is showing — the card's parent session, a child
  // session opened via "Jump into session", or a standalone subagent
  // session opened by bare id (coordinator chat).
  const viewer = $("session-viewer");
  const sessionIdEl = $("session-viewer-session-id");
  const headerSessionId = sessionIdEl
    ? String(sessionIdEl.textContent || "").trim()
    : "";
  const currentSessionId =
    String(currentSessionViewId() || "").trim() || headerSessionId;
  const viewingStandalone = !viewedSessionCardId && !!viewedSessionId;
  const sessionCardId = viewingStandalone
    ? null
    : viewedSessionCardId ||
      activeSessionChatCardId() ||
      lastSessionCardId;
  if (
    viewer &&
    !viewer.hidden &&
    currentSessionId &&
    chatStreamMatchesSession(data, currentSessionId)
  ) {
    sessionStreamState = chatStreamStateForSession(
      sessionStreamState,
      currentSessionId
    );
    const observed = chatStreamStateObserve(sessionStreamState, data);
    sessionStreamState = observed.state;
    if (observed.kind === "apply" && !isInboxEvent) {
      // A live part makes a pending full refetch redundant (and would
      // clobber the incremental merge), so cancel it.
      if (sessionUpdateReloadTimer) {
        clearTimeout(sessionUpdateReloadTimer);
        sessionUpdateReloadTimer = null;
      }
      chatStreamMergePart(sessionTranscriptMessages, data, sessionStreamState);
      renderSessionTranscript(
        sessionTranscriptMessages,
        $("session-viewer-body"),
        activeSessionChatCard() || currentCard
      );
      const stepLabel = chatStreamStepLabel(data);
      updateSessionChatStatus({
        running: chatStreamEventRunning(data),
        waitingPermission: data.status === "waiting-permission",
        waitingQuestion: data.status === "waiting-answer",
        step: stepLabel,
      });
      if (
        data.status === "waiting-permission" ||
        data.status === "waiting-answer"
      ) {
        scheduleSessionGatesRefresh(sessionCardId);
      }
    }
    if (chatStreamResyncKind(observed.kind)) {
      updateChatActivity("session", { running: true, label: "Refreshing transcript…", kind: "refreshing", touch: false });
      if (sessionCardId) {
        if (sessionUpdateReloadTimer) clearTimeout(sessionUpdateReloadTimer);
        const scheduledGeneration = sessionLoadGeneration;
        const scheduledCardId = sessionCardId;
        sessionUpdateReloadTimer = setTimeout(async () => {
          sessionUpdateReloadTimer = null;
          if (sessionReloadTimerIsStale(scheduledGeneration, scheduledCardId)) return;
          await loadSessionMessages(scheduledCardId).catch(() => {});
        }, 300);
      } else if (viewedSessionId) {
        const standaloneId = viewedSessionId;
        if (sessionUpdateReloadTimer) clearTimeout(sessionUpdateReloadTimer);
        const scheduledGeneration = sessionLoadGeneration;
        sessionUpdateReloadTimer = setTimeout(async () => {
          sessionUpdateReloadTimer = null;
          if (sessionReloadTimerIsStale(scheduledGeneration)) return;
          if (viewedSessionId && !viewedSessionCardId && viewedSessionId === standaloneId) {
            await openSessionById(standaloneId).catch(() => {});
          }
        }, 300);
      }
    }
  }
  // Keep the active session tab's cached runtime state aligned with the
  // live globals updated above.
  const activeStreamTab = activeSessionChatTab();
  if (activeStreamTab && viewer && !viewer.hidden) {
    activeStreamTab.messages = sessionTranscriptMessages;
    activeStreamTab.streamState = sessionStreamState;
    activeStreamTab.viewedSessionId = viewedSessionId;
    activeStreamTab.viewedSessionCardId = viewedSessionCardId;
    activeStreamTab.sessionRunning = sessionChatRunning;
  }
  // Coordinator chat surface: only when the event belongs to the
  // transcript currently on screen (explicit upstream session id match).
  if (
    coordinatorUpstreamSessionId &&
    chatStreamMatchesSession(data, coordinatorUpstreamSessionId)
  ) {
    coordinatorStreamState = chatStreamStateForSession(
      coordinatorStreamState,
      coordinatorUpstreamSessionId
    );
    const observed = chatStreamStateObserve(coordinatorStreamState, data);
    coordinatorStreamState = observed.state;
    if (observed.kind === "apply" && !isInboxEvent) {
      chatStreamMergePart(
        coordinatorTranscriptMessages,
        data,
        coordinatorStreamState
      );
      noteCoordinatorLiveTurnMessage(chatStreamPartIds(data).messageId);
      renderSessionTranscript(
        coordinatorTranscriptMessages,
        $("coordinator-chat-messages"),
        { session_id: coordinatorUpstreamSessionId }
      );
      setCoordinatorChatStatus(chatStreamEventRunning(data), chatStreamStepLabel(data));
      if (
        data.status === "waiting-permission" ||
        data.status === "waiting-answer"
      ) {
        loadPermissions();
        loadQuestions();
      }
    }
    if (chatStreamResyncKind(observed.kind)) {
      updateChatActivity("coordinator", { running: true, label: "Refreshing transcript…", kind: "refreshing", touch: false });
      const pid = currentProjectId;
      if (pid && !isAllProjectsView) {
        if (coordinatorChatReloadTimer) clearTimeout(coordinatorChatReloadTimer);
        coordinatorChatReloadTimer = setTimeout(async () => {
          coordinatorChatReloadTimer = null;
          await loadCoordinatorChat(pid).catch(() => {});
        }, 300);
      }
    }
  }
}

function normalizeChatMessage(message) {
  if (message === null || message === undefined) return null;
  if (typeof message === "string") {
    return { id: "", role: "system", rawRole: "system", author: "", agent: "",
      text: message, files: [], actions: [], parts: null, createdAt: "", raw: message };
  }
  const rawRole = String(message.type || message.role || "").toLowerCase();
  const role = rawRole === "coordinator" ? "assistant" : rawRole || "system";
  const parts = Array.isArray(message.parts) ? message.parts
    : Array.isArray(message.content) ? message.content : null;
  let text = typeof message.body === "string" ? String(message.body)
    : typeof message.text === "string" ? message.text : "";
  if (!text && parts) {
    text = parts.map((p) => (p && typeof p.text === "string" ? p.text : "")).join("");
  }
  return {
    id: message.id || "", role, rawRole: rawRole || "system",
    author: message.author_name || message.author || "",
    agent: message.agent || message.agent_slug || message.agent_name || "",
    text, parts,
    files: Array.isArray(message.files) ? message.files
      : Array.isArray(message.attachments) ? message.attachments : [],
    actions: Array.isArray(message.actions) ? message.actions : [],
    createdAt: message.created_at || "", raw: message,
  };
}

// Shared transcript renderer for both surfaces: patches existing nodes
// incrementally (scroll/details preserved) via renderSessionTranscript.
function renderChatMessages(messages, container, ctx) {
  const options = ctx || {};
  const el = container
    || (options.surface === "coordinator" ? $("coordinator-chat-messages")
      : $("session-viewer-body"));
  if (!el) return;
  renderSessionTranscript(Array.isArray(messages) ? messages : [], el, options.card || null);
}

function mountChatShell(host, options) {
  const opts = options || {};
  const template = $("chat-shell-template");
  if (!host || !template || !template.content) return null;
  host.innerHTML = "";
  host.appendChild(template.content.cloneNode(true));
  const idMap = opts.idMap || {};
  if (Object.keys(idMap).length > 0) {
    for (const el of host.querySelectorAll("[id]")) {
      if (idMap[el.id]) el.id = idMap[el.id];
    }
  }
  const root = host.querySelector(".chat-shell");
  if (!root) return null;
  const shell = {
    host, root, surface: opts.surface || "coordinator",
    title: root.querySelector(".chat-shell-title"),
    subtitle: root.querySelector(".chat-shell-subtitle"),
    controls: root.querySelector(".chat-shell-controls"),
    headerActions: root.querySelector(".chat-shell-header-actions"),
    transcript: root.querySelector(".chat-shell-transcript"),
    permissions: root.querySelector(".chat-shell-permissions"),
    form: root.querySelector(".chat-shell-composer"),
    input: root.querySelector(".chat-shell-input"),
    send: root.querySelector(".chat-shell-send"),
    stop: root.querySelector(".chat-shell-stop"),
    file: root.querySelector(".chat-shell-file"),
    chips: root.querySelector(".chat-shell-attachments"),
    error: root.querySelector(".chat-shell-error"),
    retry: root.querySelector(".chat-shell-retry"),
    attachments: [], busy: false,
    onSend: opts.onSend || null, onStop: opts.onStop || null,
    errorPrefix: opts.errorPrefix || "Message failed",
  };
  shell.setTitle = (t) => { if (shell.title) shell.title.textContent = t || ""; };
  shell.setSubtitle = (t) => { if (shell.subtitle) shell.subtitle.textContent = t || ""; };
  shell.setError = (m) => { if (!shell.error) return; shell.error.textContent = m || ""; shell.error.hidden = !m; };
  shell.setBusy = (busy) => {
    shell.busy = !!busy;
    if (shell.form) shell.form.dataset.busy = busy ? "true" : "false";
    if (shell.send) shell.send.disabled = !!busy;
    if (shell.stop) shell.stop.hidden = !busy;
  };
  shell.scrollToBottom = () => { if (shell.transcript) shell.transcript.scrollTop = shell.transcript.scrollHeight; };
  shell.renderAttachments = () => {
    if (!shell.chips) return;
    shell.chips.innerHTML = "";
    shell.attachments.forEach((a, i) => {
      const chip = document.createElement("span");
      chip.className = "badge chat-attach-chip";
      chip.textContent = a.name || "attachment";
      const rm = document.createElement("button");
      rm.type = "button"; rm.textContent = "×";
      rm.addEventListener("click", () => { shell.attachments.splice(i, 1); shell.renderAttachments(); });
      chip.appendChild(document.createTextNode(" "));
      chip.appendChild(rm);
      shell.chips.appendChild(chip);
    });
  };
  shell.submit = async () => {
    if (!shell.input || !shell.onSend || shell.busy) return;
    const text = shell.input.value.trim();
    if (!text) return;
    const files = shell.attachments.slice();
    shell.setError(""); shell.setBusy(true);
    try {
      await shell.onSend(text, files, shell);
      shell.input.value = ""; shell.attachments = []; shell.renderAttachments();
    } catch (e) {
      shell.setError(shell.errorPrefix + ": " + e.message);
    } finally { shell.setBusy(false); }
  };
  if (shell.form) shell.form.addEventListener("submit", (e) => { e.preventDefault(); shell.submit(); });
  if (shell.input) shell.input.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); shell.submit(); }
  });
  if (shell.file) shell.file.addEventListener("change", async (e) => {
    for (const f of Array.from(e.target.files || [])) shell.attachments.push({ name: f.name, file: f });
    shell.renderAttachments(); e.target.value = "";
  });
  if (shell.stop) shell.stop.addEventListener("click", async () => {
    if (!shell.onStop) return;
    try { await shell.onStop(shell); } catch (e) { shell.setError("Stop failed: " + e.message); }
  });
  return shell;
}

function mountChatShells() {
  // Mount template clones into detached hosts and bind the shell handles to
  // the live surfaces (which carry the same ids/classes), so both surfaces
  // share one shell contract without duplicating live DOM ids.
  const coordinatorChatHost = document.createElement("div");
  const sessionViewerHost = document.createElement("div");
  coordinatorChatShell = mountChatShell(coordinatorChatHost, {
    idMap: COORDINATOR_CHAT_ID_MAP, surface: "coordinator",
  });
  sessionChatShell = mountChatShell(sessionViewerHost, {
    idMap: SESSION_CHAT_ID_MAP, surface: "session",
  });
  if (coordinatorChatShell) {
    coordinatorChatShell.transcript = $("coordinator-chat-messages");
    coordinatorChatShell.input = $("coordinator-chat-input");
    coordinatorChatShell.send = $("coordinator-chat-send-btn");
    coordinatorChatShell.stop = $("coordinator-chat-interrupt-btn");
    coordinatorChatShell.form = $("coordinator-chat-form");
    coordinatorChatShell.error = $("coordinator-chat-error");
    coordinatorChatShell.retry = $("coordinator-chat-retry");
  }
  if (sessionChatShell) {
    sessionChatShell.transcript = $("session-viewer-body");
    sessionChatShell.input = $("session-chat-input");
    sessionChatShell.send = $("session-chat-send-btn");
    sessionChatShell.stop = $("session-chat-stop-btn");
    sessionChatShell.form = $("session-chat-form");
    sessionChatShell.error = $("session-chat-error");
    sessionChatShell.retry = $("session-chat-retry");
  }
  wireChatFailedRetryButtons();
  return { coordinatorChatShell, sessionChatShell };
}

// --- Top chat frame tabs (OPENCO-177) -----------------------------------
// Multiple chat tabs share one top frame: the coordinator chat is a
// non-closable tab and each opened card/session chat is its own tab. The
// single shared session DOM is reused; every session tab stores its own
// transcript, stream reducer, cursor, draft, attachments, child-session
// navigation and scroll position so switching tabs preserves them.

function chatTabIdForCard(cardOrId) {
  const id = typeof cardOrId === "object" && cardOrId ? cardOrId.id : cardOrId;
  return id ? "card:" + String(id) : "";
}

function chatTabIdForSession(sessionId) {
  return sessionId ? "session:" + String(sessionId) : "";
}

function findChatTabById(id) {
  if (!id) return null;
  for (const tab of chatTabsState.tabs || []) {
    if (tab && String(tab.id) === String(id)) return tab;
  }
  return null;
}

function findChatTabByCardId(cardId) {
  if (!cardId) return null;
  for (const tab of chatTabsState.tabs || []) {
    // Standalone/reviewer tabs may keep card context for headers/gates, but
    // they are not the card's own session tab.
    if (!tab || tab.kind !== "session" || tab.standalone) continue;
    if (String(tab.cardId || "") === String(cardId)) return tab;
    if (tab.card && String(tab.card.id || "") === String(cardId)) return tab;
  }
  return null;
}

function findChatTabBySessionId(sessionId) {
  if (!sessionId) return null;
  for (const tab of chatTabsState.tabs || []) {
    if (!tab || tab.kind !== "session" || tab.standalone) continue;
    if (String(tab.sessionId || "") === String(sessionId)) return tab;
  }
  return null;
}

function findStandaloneChatTabBySessionId(sessionId) {
  if (!sessionId) return null;
  for (const tab of chatTabsState.tabs || []) {
    if (!tab || tab.kind !== "session" || !tab.standalone) continue;
    if (
      String(tab.viewedSessionId || "") === String(sessionId) ||
      String(tab.sessionId || "") === String(sessionId)
    ) {
      return tab;
    }
  }
  return null;
}

function activeSessionChatTab() {
  const active = chatTabsActive(chatTabsState);
  return active && active.kind === "session" ? active : null;
}

function activeSessionChatCard() {
  const tab = activeSessionChatTab();
  return tab && tab.card ? tab.card : null;
}

function activeSessionChatCardId() {
  const tab = activeSessionChatTab();
  if (tab) {
    return String(tab.cardId || (tab.card && tab.card.id) || "");
  }
  return currentCard && currentCard.id ? String(currentCard.id) : "";
}

// Card behind the active card-session tab, or null for a standalone
// session tab (no board card). Palette/slash actions use this instead of a
// possibly stale drawer currentCard.
function activeSessionCommandCard() {
  const tab = activeSessionChatTab();
  if (tab) {
    if (tab.card) return tab.card;
    const id = tab.cardId || (tab.card && tab.card.id) || "";
    return id ? { id: String(id) } : null;
  }
  return currentCard && currentCard.id ? currentCard : null;
}

function sessionCardForChat(cardId) {
  if (!cardId) return null;
  const tab = findChatTabByCardId(cardId);
  if (tab && tab.card) return tab.card;
  if (currentCard && String(currentCard.id) === String(cardId)) return currentCard;
  return null;
}

function chatTabSpecForCard(card, options) {
  const opts = options || {};
  if (!card || !card.id) return null;
  const cardId = String(card.id);
  const sessionId = String(
    opts.sessionId !== undefined ? opts.sessionId : (card.session_id || "")
  );
  return {
    id: chatTabIdForCard(cardId),
    kind: "session",
    cardId: cardId,
    card: card,
    sessionId: sessionId,
    ticket_key: card.ticket_key || "",
    title: opts.tabTitle || card.title || "Session",
    closable: true,
  };
}

function applyChatTabPanels() {
  const active = chatTabsActive(chatTabsState);
  const coordinatorPanel = $("coordinator-chat-section");
  const sessionPanel = $("session-viewer");
  const coordinatorActive =
    !active || active.kind === "coordinator" || active.id === "coordinator";
  if (coordinatorPanel) coordinatorPanel.hidden = !coordinatorActive;
  if (sessionPanel) sessionPanel.hidden = coordinatorActive;
}

function renderChatTabs() {
  const tabsEl = $("chat-tabs");
  const focusedEl = typeof document !== "undefined" ? document.activeElement : null;
  const focusKey =
    tabsEl && focusedEl && tabsEl.contains(focusedEl)
      ? focusedEl.getAttribute("data-chat-tab-close") !== null
        ? { attr: "data-chat-tab-close", value: focusedEl.getAttribute("data-chat-tab-close") }
        : { attr: "data-chat-tab", value: focusedEl.getAttribute("data-chat-tab") }
      : null;
  if (tabsEl) {
    tabsEl.innerHTML = "";
    for (const tab of chatTabsState.tabs || []) {
      if (!tab) continue;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "chat-tab" + (tab.active ? " is-active" : "");
      btn.id =
        tab.id === "coordinator"
          ? "chat-tab-coordinator"
          : "chat-tab-" + String(tab.id).replace(/[^a-zA-Z0-9_-]/g, "_");
      btn.setAttribute("role", "tab");
      btn.setAttribute("data-chat-tab", tab.id);
      btn.setAttribute("aria-selected", tab.active ? "true" : "false");
      btn.setAttribute(
        "aria-controls",
        tab.kind === "coordinator" ? "coordinator-chat-section" : "session-viewer"
      );
      btn.setAttribute("tabindex", tab.active ? "0" : "-1");
      btn.textContent = tab.label || chatTabsLabel(tab);
      const tabId = tab.id;
      btn.addEventListener("click", () => activateChatTab(tabId));
      btn.addEventListener("keydown", (event) => {
        if (!event) return;
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          activateChatTab(tabId);
        } else if (event.key === "ArrowRight" || event.key === "ArrowLeft") {
          event.preventDefault();
          cycleChatTab(tabId, event.key === "ArrowRight" ? 1 : -1);
        } else if (event.key === "Home" || event.key === "End") {
          event.preventDefault();
          const tabs = chatTabsState.tabs || [];
          if (tabs.length) {
            activateChatTab(event.key === "Home" ? tabs[0].id : tabs[tabs.length - 1].id);
          }
        } else if (event.key === "Delete" && tab.closable) {
          event.preventDefault();
          closeChatTab(tabId);
        }
      });
      tabsEl.appendChild(btn);
      if (tab.closable) {
        const closeBtn = document.createElement("button");
        closeBtn.type = "button";
        closeBtn.className = "chat-tab-close";
        closeBtn.setAttribute("aria-label", "Close tab " + (tab.label || ""));
        closeBtn.setAttribute("data-chat-tab-close", tab.id);
        closeBtn.textContent = "×";
        closeBtn.addEventListener("click", (event) => {
          if (event && typeof event.stopPropagation === "function") {
            event.stopPropagation();
          }
          closeChatTab(tabId);
        });
        tabsEl.appendChild(closeBtn);
      }
    }
  }
  applyChatTabPanels();
  if (focusKey && tabsEl) {
    // Re-rendering replaces the buttons, so restore keyboard focus to the
    // equivalent tab/close control (or the active tab when it disappeared).
    const next =
      tabsEl.querySelector("[" + focusKey.attr + '="' + focusKey.value + '"]') ||
      tabsEl.querySelector(".chat-tab.is-active");
    if (next && next.focus) {
      try { next.focus(); } catch (e) { /* ignore */ }
    }
  }
  return chatTabsState;
}

function cycleChatTab(fromId, delta) {
  const tabs = chatTabsState.tabs || [];
  if (!tabs.length) return chatTabsActive(chatTabsState);
  let index = tabs.findIndex((t) => t && String(t.id) === String(fromId));
  if (index < 0) index = 0;
  const step = delta < 0 ? -1 : 1;
  for (let tries = 0; tries < tabs.length; tries += 1) {
    index = (index + step + tabs.length) % tabs.length;
    if (tabs[index]) return activateChatTab(tabs[index].id);
  }
  return chatTabsActive(chatTabsState);
}

function saveActiveSessionTabState() {
  const active = chatTabsActive(chatTabsState);
  if (!active || active.kind !== "session") return;
  // Keep this tab's cached transcript when a load already re-keyed the
  // shared globals to another card (messages then differ by identity and
  // the tab is marked needsRefresh instead of being clobbered here).
  if (
    active.messages === sessionTranscriptMessages ||
    !Array.isArray(active.messages)
  ) {
    active.messages = Array.isArray(sessionTranscriptMessages)
      ? sessionTranscriptMessages
      : (active.messages || []);
  }
  active.streamState = sessionStreamState;
  active.nextCursor = sessionChatNextCursor;
  active.cursorUrl = sessionChatCursorUrl;
  active.viewedSessionId = viewedSessionId;
  active.viewedSessionCardId = viewedSessionCardId;
  active.viewedSessionDescriptor = viewedSessionDescriptor;
  active.viewStack = sessionViewStack.slice();
  const inputEl = $("session-chat-input");
  let draftValue = inputEl
    ? String(inputEl.value || "")
    : (typeof active.draft === "string" ? active.draft : "");
  // History browsing is transient: switching tabs resets it, so save the
  // draft captured before browsing rather than the browsed history entry.
  const historyState = chatPromptHistoryState.session;
  if (
    inputEl &&
    historyState &&
    historyState.browsing &&
    historyState.activeKey === chatComposerHistoryScope("session")
  ) {
    draftValue = historyState.draft;
  }
  active.draft = draftValue;
  active.attachments = Array.isArray(pendingSessionAttachments)
    ? pendingSessionAttachments.slice()
    : [];
  const bodyEl = $("session-viewer-body");
  active.scrollTop =
    bodyEl && typeof bodyEl.scrollTop === "number"
      ? bodyEl.scrollTop
      : active.scrollTop;
  active.sessionRunning = !!sessionChatRunning;
  active.sendInFlight = !!sessionChatSendInFlight;
  active.permissions = Array.isArray(active.permissions)
    ? active.permissions.slice()
    : [];
  active.questions = Array.isArray(active.questions)
    ? active.questions.slice()
    : [];
  active.lastSessionCardId = lastSessionCardId || active.lastSessionCardId || null;
  active.activityState = cloneSessionChatActivityState(sessionChatActivityState);
  const statusEl = $("session-viewer-status");
  if (statusEl) active.statusText = String(statusEl.textContent || "");
  if (!active.cardId && active.card && active.card.id) {
    active.cardId = String(active.card.id);
  }
  if (!active.sessionId && viewedSessionId) {
    active.sessionId = String(viewedSessionId);
  }
  if (!active.sessionId && active.card && active.card.session_id) {
    active.sessionId = String(active.card.session_id);
  }
  if (!active.lastSessionCardId && active.cardId) {
    active.lastSessionCardId = active.cardId;
  }
}

function syncActiveChatTabState(expectedCardId) {
  const active = activeSessionChatTab();
  if (!active) return;
  if (expectedCardId) {
    const cardMatch = active.cardId && String(active.cardId) === String(expectedCardId);
    const sessionMatch =
      active.sessionId && viewedSessionId &&
      String(active.sessionId) === String(viewedSessionId);
    if (!cardMatch && !sessionMatch) return;
  }
  active.messages = Array.isArray(sessionTranscriptMessages)
    ? sessionTranscriptMessages
    : [];
  active.streamState = sessionStreamState;
  active.nextCursor = sessionChatNextCursor;
  active.cursorUrl = sessionChatCursorUrl;
  active.viewedSessionId = viewedSessionId;
  active.viewedSessionCardId = viewedSessionCardId;
  active.viewedSessionDescriptor = viewedSessionDescriptor;
  active.viewStack = sessionViewStack.slice();
  active.lastSessionCardId = lastSessionCardId || active.lastSessionCardId || null;
  active.activityState = cloneSessionChatActivityState(sessionChatActivityState);
  active.sessionRunning = !!sessionChatRunning;
  active.sendInFlight = !!sessionChatSendInFlight;
  active.permissions = Array.isArray(active.permissions)
    ? active.permissions.slice()
    : [];
  active.questions = Array.isArray(active.questions)
    ? active.questions.slice()
    : [];
  if (!active.sessionId && active.card && active.card.session_id) {
    active.sessionId = String(active.card.session_id);
  }
}

function restoreActiveChatTab() {
  applyChatTabPanels();
  const active = chatTabsActive(chatTabsState);
  resetChatPromptHistoryState("session");
  if (!active || active.kind !== "session") {
    // No active session tab: clear any gates inherited from the previously
    // active session in the shared container.
    renderSessionPermissions([], undefined);
    renderSessionQuestions([]);
    restoreSessionChatActivityForTab(null);
    restoreActiveTabComposerState(active);
    if (active) restoreActiveTabInsights(active);
    return;
  }
  const card = active.card || null;
  const cardId = active.cardId || (card && card.id) || "";
  const baseSessionId = active.sessionId || (card && card.session_id) || "";
  sessionTranscriptMessages = Array.isArray(active.messages)
    ? active.messages
    : [];
  sessionStreamState =
    active.streamState ||
    chatStreamStateForSession(sessionStreamState, active.viewedSessionId || baseSessionId);
  sessionChatNextCursor = active.nextCursor || null;
  sessionChatCursorUrl = active.cursorUrl || null;
  sessionChatLoadingOlder = false;
  viewedSessionId = active.viewedSessionId || null;
  viewedSessionCardId = active.viewedSessionCardId || null;
  viewedSessionDescriptor = active.viewedSessionDescriptor || null;
  sessionViewStack.length = 0;
  (active.viewStack || []).forEach((id) => sessionViewStack.push(id));
  lastSessionCardId = active.lastSessionCardId || cardId || null;
  lastSessionDraftCardId = cardId || null;
  pendingSessionAttachments = Array.isArray(active.attachments)
    ? active.attachments.slice()
    : [];
  sessionChatRunning = !!active.sessionRunning;
  sessionChatSendInFlight = !!active.sendInFlight;
  restoreSessionChatActivityForTab(active);
  const sessionIdEl = $("session-viewer-session-id");
  if (sessionIdEl) {
    sessionIdEl.textContent = active.viewedSessionId || baseSessionId || "";
  }
  const titleEl = $("session-viewer-title");
  if (titleEl) {
    const key = active.ticket_key || (card && card.ticket_key) || "";
    const title = active.title || (card && card.title) || active.label || "Session";
    titleEl.textContent = key ? key + " · " + title : title;
  }
  const agentModelEl = $("session-viewer-agent-model");
  if (agentModelEl && card) {
    const slug = card.agent_slug || card.agent_id || "";
    const modelLabel = card.agent_model_id
      ? formatProviderModel(
          card.agent_provider_id,
          card.agent_model_id,
          card.agent_variant
        )
      : "";
    agentModelEl.textContent = [slug, modelLabel].filter(Boolean).join(" · ");
  }
  const inputEl = $("session-chat-input");
  if (inputEl) inputEl.value = typeof active.draft === "string" ? active.draft : "";
  renderSessionAttachmentChips();
  renderSessionChatQueue();
  if (typeof updateSessionViewNav === "function") updateSessionViewNav();
  applyChatShellModeUi("session");
  if (typeof updateSessionComposerState === "function") updateSessionComposerState();
  // Always re-render both inline gate containers from this tab's own state:
  // an empty/absent list must clear gates inherited from another tab.
  renderSessionPermissions(active.permissions || [], cardId || undefined);
  renderSessionQuestions(active.questions || []);
  if (!active.sendInFlight) clearSessionChatOptimistic();
  const bodyEl = $("session-viewer-body");
  if (bodyEl) {
    renderSessionTranscript(sessionTranscriptMessages, bodyEl, card);
    if (typeof active.scrollTop === "number" && active.scrollTop > 0) {
      bodyEl.scrollTop = active.scrollTop;
    }
    bodyEl.setAttribute(
      "aria-busy",
      active.sessionRunning || active.sendInFlight ? "true" : "false"
    );
  }
  const statusEl = $("session-viewer-status");
  if (statusEl) {
    if (typeof active.statusText === "string") {
      statusEl.textContent = active.statusText;
    } else {
      statusEl.textContent = active.sessionRunning ? "● running" : "idle";
    }
  }
  restoreActiveTabComposerState(active);
  restoreActiveTabInsights(active);
}

function openChatTab(tabSpec) {
  const spec = Object.assign({}, tabSpec || {});
  spec.kind = spec.kind || "session";
  const standaloneSpec = !!spec.standalone;
  if (sessionUpdateReloadTimer) {
    clearTimeout(sessionUpdateReloadTimer);
    sessionUpdateReloadTimer = null;
  }
  if (!spec.id) {
    if (spec.cardId) spec.id = chatTabIdForCard(spec.cardId);
    else if (spec.card && spec.card.id) spec.id = chatTabIdForCard(spec.card.id);
    else if (spec.sessionId) spec.id = chatTabIdForSession(spec.sessionId);
  }
  if (!spec.id) return null;
  let existing = findChatTabById(spec.id);
  if (!existing && !standaloneSpec && spec.cardId) {
    existing = findChatTabByCardId(spec.cardId);
  }
  if (!existing && !standaloneSpec && spec.card && spec.card.id) {
    existing = findChatTabByCardId(spec.card.id);
  }
  if (!existing && spec.sessionId) {
    existing = standaloneSpec
      ? findStandaloneChatTabBySessionId(spec.sessionId)
      : findChatTabBySessionId(spec.sessionId);
  }
  if (existing) {
    if (spec.title) existing.title = spec.title;
    if (spec.ticket_key) existing.ticket_key = spec.ticket_key;
    if (spec.card) existing.card = spec.card;
    if (spec.cardId) existing.cardId = String(spec.cardId);
    if (spec.sessionId) existing.sessionId = String(spec.sessionId);
    if (spec.standalone !== undefined) existing.standalone = !!spec.standalone;
    if (spec.viewedSessionId !== undefined) {
      existing.viewedSessionId = spec.viewedSessionId;
    }
    if (spec.viewedSessionCardId !== undefined) {
      existing.viewedSessionCardId = spec.viewedSessionCardId;
    }
    if (spec.viewedSessionDescriptor !== undefined) {
      existing.viewedSessionDescriptor = spec.viewedSessionDescriptor;
    }
    if (Array.isArray(spec.viewStack)) existing.viewStack = spec.viewStack.slice();
    existing.label = chatTabsLabel(existing);
    activateChatTab(existing.id);
    refreshChatTabIfStale(existing);
    return existing;
  }
  const previous = chatTabsActive(chatTabsState);
  const previousPendingLoad =
    sessionLoadGeneration > 0 &&
    sessionLoadPendingGeneration === sessionLoadGeneration;
  saveActiveSessionTabState();
  saveActiveTabComposerState();
  const opened = chatTabsOpen(chatTabsState, spec);
  if (!opened) return null;
  opened.standalone = standaloneSpec;
  opened.cardId = spec.cardId
    ? String(spec.cardId)
    : (spec.card && spec.card.id ? String(spec.card.id) : "");
  opened.card = spec.card || null;
  opened.sessionId = spec.sessionId ? String(spec.sessionId) : "";
  opened.viewedSessionId = spec.viewedSessionId || null;
  opened.viewedSessionCardId = spec.viewedSessionCardId || null;
  opened.viewedSessionDescriptor = spec.viewedSessionDescriptor || null;
  opened.viewStack = Array.isArray(spec.viewStack) ? spec.viewStack.slice() : [];
  const savedDraft = opened.cardId
    ? loadChatDraft("session:" + opened.cardId)
    : { text: "", attachments: [] };
  opened.draft =
    typeof spec.draft === "string" ? spec.draft : (savedDraft.text || "");
  opened.attachments = Array.isArray(spec.attachments)
    ? spec.attachments.slice()
    : (savedDraft.attachments || []);
  opened.messages = Array.isArray(spec.messages) ? spec.messages : [];
  opened.streamState =
    spec.streamState ||
    chatStreamStateInit("", opened.viewedSessionId || opened.sessionId || "");
  opened.nextCursor = spec.nextCursor || null;
  opened.cursorUrl = spec.cursorUrl || null;
  opened.scrollTop = typeof spec.scrollTop === "number" ? spec.scrollTop : 0;
  opened.sessionRunning = false;
  opened.sendInFlight = false;
  opened.activityState = cloneSessionChatActivityState(null);
  opened.lastSessionCardId = opened.cardId || null;
  opened.label = chatTabsLabel(opened);
  const openedCard = opened.card || null;
  opened.composerControls = {
    provider: (openedCard && (openedCard.agent_provider_id || openedCard.model_provider_id)) || "",
    model: (openedCard && (openedCard.agent_model_id || openedCard.model_id)) || "",
    agent: (openedCard && (openedCard.agent_slug || openedCard.agent_id)) || "",
    variant: (openedCard && (openedCard.agent_variant || openedCard.model_variant)) || "",
  };
  if (!previous || String(previous.id) !== String(opened.id)) {
    // Switching tabs: invalidate any in-flight transcript load and mark the
    // outgoing session tab stale if its load was interrupted.
    if (previous && previous.kind === "session" && previousPendingLoad) {
      previous.needsRefresh = true;
    }
    sessionLoadGeneration += 1;
    sessionLoadPendingGeneration = 0;
    clearSessionChatOptimistic();
  }
  renderChatTabs();
  restoreActiveChatTab();
  if (
    opened.kind === "session" &&
    (opened.cardId || (opened.card && opened.card.id))
  ) {
    startSessionViewerAutoRefresh();
  } else {
    stopSessionViewerAutoRefresh();
  }
  return opened;
}

function activateChatTab(id) {
  const target = findChatTabById(id);
  if (!target) return chatTabsActive(chatTabsState);
  if (sessionUpdateReloadTimer) {
    clearTimeout(sessionUpdateReloadTimer);
    sessionUpdateReloadTimer = null;
  }
  const outgoing = chatTabsActive(chatTabsState);
  const switching = !outgoing || String(outgoing.id) !== String(target.id);
  const outgoingPendingLoad =
    sessionLoadGeneration > 0 &&
    sessionLoadPendingGeneration === sessionLoadGeneration;
  saveActiveSessionTabState();
  saveActiveTabComposerState();
  chatTabsActivate(chatTabsState, target.id);
  resetChatPromptHistoryState("session");
  if (switching) {
    // Composer menus and inline slash-command output are per-tab state too.
    hideChatComposerMenu("coordinator");
    hideChatComposerMenu("session");
    clearChatCommandOutput("coordinator");
    clearChatCommandOutput("session");
    // In-flight loads from the outgoing tab must not render into the newly
    // active tab; reload it when the user returns if one was interrupted.
    if (outgoing && outgoing.kind === "session" && outgoingPendingLoad) {
      outgoing.needsRefresh = true;
    }
    sessionLoadGeneration += 1;
    sessionLoadPendingGeneration = 0;
  }
  renderChatTabs();
  const active = chatTabsActive(chatTabsState);
  if (switching) clearSessionChatOptimistic();
  // Restore the target tab's composer text, attachments and scroll state.
  restoreActiveChatTab();
  if (active && active.kind === "session") {
    const inputEl = $("session-chat-input");
    if (inputEl) inputEl.value = active.draft || "";
    applyChatShellModeUi("session");
  }
  if (
    active &&
    active.kind === "session" &&
    (active.cardId || (active.card && active.card.id))
  ) {
    startSessionViewerAutoRefresh();
  } else {
    stopSessionViewerAutoRefresh();
  }
  refreshChatTabIfStale(active);
  return active;
}

// A background tab that saw a stream gap/reset is marked needsRefresh; a
// full reload on activation reconciles it instead of showing a stale
// transcript until the safety poll catches up.
function refreshChatTabIfStale(tab) {
  if (!tab || tab.kind !== "session" || !tab.needsRefresh) return;
  tab.needsRefresh = false;
  const cardId = tab.cardId || (tab.card && tab.card.id) || "";
  if (cardId) {
    loadSessionMessages(cardId).catch(() => {});
  } else if (tab.viewedSessionId) {
    openSessionById(tab.viewedSessionId).catch(() => {});
  }
}

function closeChatTab(id) {
  const target = findChatTabById(id);
  if (!target) return false;
  const active = chatTabsActive(chatTabsState);
  const closingActive = !!active && String(active.id) === String(target.id);
  if (closingActive) saveActiveSessionTabState();
  const closed = chatTabsClose(chatTabsState, target.id);
  if (!closed) return false;
  resetChatPromptHistoryState("session");
  if (closingActive) {
    if (sessionUpdateReloadTimer) {
      clearTimeout(sessionUpdateReloadTimer);
      sessionUpdateReloadTimer = null;
    }
    sessionLoadGeneration += 1;
    sessionLoadPendingGeneration = 0;
    if (target.kind === "session") {
      resetChatStreamCaches("session");
      clearSessionChatOptimistic();
      clearChatCommandOutput("session");
      // Gate boxes belong to the closed tab: never leave them in the shared
      // containers for the next tab.
      const permEl = $("session-permissions");
      if (permEl) permEl.innerHTML = "";
      const questionEl = $("session-inline-questions");
      if (questionEl) questionEl.innerHTML = "";
    }
  }
  renderChatTabs();
  if (closingActive) {
    restoreActiveChatTab();
    const nextActive = chatTabsActive(chatTabsState);
    if (
      nextActive &&
      nextActive.kind === "session" &&
      (nextActive.cardId || (nextActive.card && nextActive.card.id))
    ) {
      startSessionViewerAutoRefresh();
    } else {
      stopSessionViewerAutoRefresh();
    }
  } else {
    const hasSessionTabs = (chatTabsState.tabs || []).some(
      (tab) => tab && tab.kind === "session"
    );
    if (!hasSessionTabs) stopSessionViewerAutoRefresh();
  }
  return true;
}

// Card-face / drawer entry point into a session chat tab (parity 2/6).
async function openCardSessionChat(card) {
  if (!card || !card.id) return null;
  const startedFresh = !findChatTabByCardId(card.id);
  let fresh = card;
  try {
    const fetched = await fetchJson(`/api/cards/${card.id}`);
    if (fetched && fetched.id) fresh = fetched;
  } catch (e) { /* fall back to the board card */ }
  const tab = openChatTab(chatTabSpecForCard(fresh));
  if (startedFresh) {
    await loadSessionMessages(fresh.id).catch(() => {});
    startSessionViewerAutoRefresh();
    const bodyEl = $("session-viewer-body");
    if (bodyEl) bodyEl.scrollTop = bodyEl.scrollHeight;
    const inputEl = $("session-chat-input");
    if (inputEl) {
      try { inputEl.focus(); } catch (e) { /* ignore */ }
    }
  }
  return tab;
}

function openSessionChatModal() {
  if (!currentCard || !currentCard.id) return null;
  const existing = findChatTabByCardId(currentCard.id);
  const tab = openChatTab(chatTabSpecForCard(currentCard));
  if (!existing) {
    loadSessionMessages(currentCard.id).catch(() => {});
    startSessionViewerAutoRefresh();
  }
  return tab;
}

// ---------------------------------------------------------------- Coordinator Chat

function chatMessageHtml(text) { return markdownLite(String(text ?? "")); }

function renderCoordinatorChatMessage(message) {
  const el = document.createElement("div");
  el.className = "coordinator-chat-message coordinator-chat-message-" + (message.role || "");
  const meta = document.createElement("div");
  meta.className = "coordinator-chat-meta";
  meta.textContent =
    (message.author_name || message.role || "") +
    (message.created_at ? " · " + message.created_at : "");
  el.appendChild(meta);
  const body = document.createElement("div");
  body.className = "coordinator-chat-body";
  const isUser = message.role === "user";
  // A stored user body may be the raw upstream coordinator prompt (the
  // direct-sync import or a recovered turn): show only the user's own text,
  // never the board-added priming instructions, and use the same text for
  // Edit/Retry.
  const parsedPrompt = isUser ? parseCoordinatorUserPrompt(message.body || "") : null;
  const displayText = parsedPrompt ? parsedPrompt.userText : (message.body || "");
  // Stored turns carry their full upstream parts: render them through
  // the shared session message renderer (tool/reasoning/step parts)
  // so the fallback history matches the live transcript even when
  // the upstream transcript fetch fails.
  const storedParts = Array.isArray(message.parts) ? message.parts : null;
  if (storedParts && storedParts.length && !isUser) {
    const rendered = sessionMessageElement(
      { type: "assistant", content: storedParts },
      null
    );
    body.innerHTML = rendered ? rendered.innerHTML : chatMessageHtml(displayText);
  } else {
    body.innerHTML = chatMessageHtml(displayText);
    // Stored user turns keep metadata-only file parts: render them so the
    // fallback history still shows attachments when the upstream
    // transcript fetch is unavailable.
    const files = sessionFileParts(message);
    if (files.length) body.insertAdjacentHTML("beforeend", sessionFilesHtml(files));
  }
  el.appendChild(body);
  if (isUser) {
    const contextHtml = systemContextNoteHtml(
      message.system_context || message.systemContext || ""
    );
    if (contextHtml) {
      const contextHost = document.createElement("div");
      contextHost.innerHTML = contextHtml;
      const contextEl = contextHost.firstElementChild;
      if (contextEl) el.appendChild(contextEl);
    }
  }
  if (isUser) {
    const editBtn = document.createElement("button");
    editBtn.type = "button";
    editBtn.className = "coordinator-chat-edit-btn chat-message-edit-btn";
    editBtn.textContent = "Edit";
    editBtn.addEventListener("click", () => {
      editChatMessage("coordinator", displayText);
    });
    el.appendChild(editBtn);
    const retryBtn = document.createElement("button");
    retryBtn.type = "button";
    retryBtn.className = "coordinator-chat-retry-btn chat-message-retry-btn";
    retryBtn.textContent = "Retry";
    retryBtn.addEventListener("click", () => {
      resendChatMessage(displayText);
    });
    el.appendChild(retryBtn);
  }
  return el;
}

// Is a coordinator-chat load/send for `projectId` (optionally captured
// at `generation`) still the live one? False once the user switches
// project (including to the All-projects view) or a newer load starts.
function coordinatorChatIsCurrent(projectId, generation) {
  if (!projectId || !currentProjectId || isAllProjectsView) return false;
  if (String(projectId) !== String(currentProjectId)) return false;
  if (generation !== undefined && generation !== null && generation !== coordinatorChatGeneration) return false;
  return true;
}

// Capture where a coordinator-chat send belongs RIGHT NOW. Queued and
// in-flight sends carry this snapshot so they post to the project/
// session that was selected at submit time, never to whatever happens
// to be selected when they flush or complete.
function captureCoordinatorChatTarget() {
  return {
    projectId: currentProjectId || null,
    coordinatorSessionId: activeCoordinatorSessionId || null,
  };
}

function coordinatorChatMatchesCurrentProject(data) {
  return !!(
    data &&
    currentProjectId &&
    !isAllProjectsView &&
    String(data.project_id || "") === String(currentProjectId)
  );
}

function updateChatNearBottom(listEl) {
  const el = listEl || $("coordinator-chat-messages");
  if (!el) return nearBottom;
  nearBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 80;
  return nearBottom;
}

function setCoordinatorChatStatus(running, label) {
  const el = $("coordinator-chat-status");
  const effectiveLabel = running
    ? (label || coordinatorChatActivityState.label || "Waiting for model…")
    : "";
  if (el) {
    el.textContent = running ? "● " + effectiveLabel : "";
    const kind = chatActivityKindFromLabel(effectiveLabel);
    const waiting = kind === "waiting-permission" || kind === "waiting-answer" || kind === "waiting-model";
    el.className = "chat-shell-status" +
      (running ? " is-running" : "") +
      (waiting ? " is-waiting" : "") +
      (kind === "reconnecting" || kind === "retrying" ? " is-reconnecting" : "") +
      (kind === "refreshing" ? " is-refreshing" : "");
  }
  updateChatActivity("coordinator", { running: !!running, label: effectiveLabel });
}

function showCoordinatorChatTyping(text) {
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return null;
  const stickToBottom = updateChatNearBottom(listEl);
  let el = listEl.querySelector(".coordinator-chat-typing");
  if (!el) {
    el = document.createElement("div");
    el.className =
      "coordinator-chat-message coordinator-chat-message-coordinator coordinator-chat-typing";
    el.setAttribute("data-chat-preserve", "true");
    el.dataset.chatKey = "__typing__";
    listEl.appendChild(el);
  }
  el.textContent = text || "Coordinator is thinking…";
  setCoordinatorChatStatus(true, text && text !== "Coordinator is thinking…"
    ? "Responding…"
    : "Thinking…");
  if (stickToBottom) listEl.scrollTop = listEl.scrollHeight;
  return el;
}

function appendOptimisticChatMessage(messageText, key) {
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return null;
  const stickToBottom = updateChatNearBottom(listEl);
  // Never clear the list here: the rendered transcript uses .sv-user /
  // .sv-assistant nodes (renderSessionTranscript), not the legacy
  // .coordinator-chat-message class, so a selector-based wipe removed
  // the whole history on every send. Appending the optimistic bubble
  // must preserve every existing node; only a sole legacy empty
  // placeholder ("No messages yet.", __empty__) is dropped.
  if (listEl.children && listEl.children.length === 1) {
    const onlyChild = listEl.children[0];
    const isEmptyPlaceholder = !!onlyChild && (
      (onlyChild.dataset && onlyChild.dataset.chatKey === "__empty__") ||
      (onlyChild.classList && onlyChild.classList.contains("sv-empty")) ||
      String(onlyChild.textContent || "").trim() === "No messages yet."
    );
    if (isEmptyPlaceholder) onlyChild.remove();
  }
  const el = renderCoordinatorChatMessage({
    role: "user",
    author_name: currentUser ? currentUser.name : "",
    body: messageText,
  });
  el.classList.add("coordinator-chat-optimistic");
  el.setAttribute("data-chat-preserve", "true");
  el.setAttribute("data-chat-optimistic", "true");
  // Durable key: a client-minted id first, re-keyed to the server turn id
  // once the POST responds, so the durable echo reconciles instead of
  // duplicating the optimistic bubble.
  el.dataset.chatKey = key || "__optimistic__";
  listEl.appendChild(el);
  fadeInNewChatMessages(listEl, ".coordinator-chat-message-user");
  const typing = showCoordinatorChatTyping("Coordinator is thinking…");
  positionCoordinatorOptimisticBubble(listEl);
  if (stickToBottom) listEl.scrollTop = listEl.scrollHeight;
  return typing;
}

function coordinatorOptimisticNodes() {
  const listEl = $("coordinator-chat-messages");
  return listEl
    ? Array.from(listEl.querySelectorAll(":scope > .coordinator-chat-optimistic"))
    : [];
}

function rekeyCoordinatorChatOptimistic(oldKey, newKey) {
  if (!newKey) return;
  coordinatorOptimisticNodes().forEach((el) => {
    if (!oldKey || el.dataset.chatKey === oldKey) el.dataset.chatKey = newKey;
  });
}

function removeCoordinatorChatOptimistic(key) {
  coordinatorOptimisticNodes().forEach((el) => {
    if (!key || el.dataset.chatKey === key) el.remove();
  });
}

function clearCoordinatorChatProvisional() {
  const listEl = $("coordinator-chat-messages");
  clearCoordinatorLiveTurnMessages();
  if (!listEl) return;
  listEl
    .querySelectorAll(".coordinator-chat-typing, .coordinator-chat-optimistic, .coordinator-chat-live-transcript")
    .forEach((el) => el.remove());
}

// A full-transcript render supersedes streamed provisional UI: the live
// holder's items are the transcript's own messages (same upstream ids),
// so keeping the holder renders every live message twice. Clearing it
// here (in the transcript render, never on a 202-pending POST) keeps
// pending-turn live visibility intact until the transcript catches up.
function clearCoordinatorChatLiveHolders(listEl) {
  const el = listEl || $("coordinator-chat-messages");
  if (!el) return;
  el.querySelectorAll(":scope > .coordinator-chat-live-transcript")
    .forEach((holder) => holder.remove());
}

// Messages that streamed into the coordinator transcript during the pending
// turn (per-part session events and live partials). They belong to the
// assistant side of the turn, i.e. BELOW the optimistic user bubble.
const coordinatorLiveTurnMessageKeys = new Set();

function noteCoordinatorLiveTurnMessage(messageId) {
  const id = String(messageId || "");
  if (id) coordinatorLiveTurnMessageKeys.add("s:" + id);
}

function clearCoordinatorLiveTurnMessages() {
  coordinatorLiveTurnMessageKeys.clear();
}

// Content fingerprint of a live/durable transcript message: type + text +
// tool lifecycle fields only, so the same upstream progress compares equal
// across the two delivery channels (chat_partial items vs merged session
// events) even though their raw JSON shape differs.
function chatLiveContentFingerprint(message) {
  const parts = Array.isArray(message && message.content)
    ? message.content
    : Array.isArray(message && message.parts) ? message.parts : null;
  if (!parts) return chatSigOf(sessionTextOf(message));
  return parts
    .map((part) => {
      if (typeof part === "string") return part;
      if (!part || typeof part !== "object") return String(part || "");
      const state = part.state && typeof part.state === "object" ? part.state : {};
      const type = String(part.type || "");
      // Reasoning's transient "thinking" marker is a render hint, not
      // content: the live item and the merged event copy differ only there.
      const status = type === "tool" ? String(state.status || part.status || "") : "";
      return [
        type,
        String(part.text || ""),
        String(part.tool || part.name || ""),
        status,
        typeof state.input === "string" ? state.input : chatSigOf(state.input),
        typeof state.output === "string" ? state.output : chatSigOf(state.output),
      ].join("\u0001");
    })
    .join("\u0002");
}

// Is this live item already rendered in the main coordinator transcript with
// the same content? Rendering it again in the live holder would duplicate the
// assistant rows and then flash them away on the next session event.
function chatLiveItemRepresented(item) {
  const key = sessionMessageKey(item);
  if (!key) return false;
  const fingerprint = chatLiveContentFingerprint(item);
  return (coordinatorTranscriptMessages || []).some(
    (message) =>
      sessionMessageKey(message) === key &&
      chatLiveContentFingerprint(message) === fingerprint
  );
}

// Keep the pending turn's optimistic user bubble above every row that belongs
// to the assistant/progress side of that turn: streamed live messages, the
// live-transcript holder, the typing row and the coordinator turn status.
// The existing node is only moved (never re-created), so its DOM identity is
// preserved and no enter animation can replay; nothing moves when the order
// is already right.
function positionCoordinatorOptimisticBubble(listEl) {
  const el = listEl || $("coordinator-chat-messages");
  if (!el || !el.children) return;
  const optimisticNodes = Array.from(
    el.querySelectorAll(":scope > .coordinator-chat-optimistic")
  );
  if (!optimisticNodes.length) return;
  let anchor = null;
  for (const child of Array.from(el.children)) {
    if (!child || optimisticNodes.indexOf(child) >= 0) continue;
    const cls = child.classList;
    if (
      cls &&
      (cls.contains("coordinator-chat-live-transcript") ||
        cls.contains("coordinator-chat-typing") ||
        cls.contains("coordinator-chat-turn"))
    ) {
      anchor = child;
      break;
    }
    const key = child.dataset ? String(child.dataset.chatKey || "") : "";
    if (key && coordinatorLiveTurnMessageKeys.has(key)) {
      anchor = child;
      break;
    }
  }
  if (!anchor) return;
  const children = Array.from(el.children);
  for (const optimistic of optimisticNodes) {
    if (children.indexOf(anchor) < children.indexOf(optimistic)) {
      el.insertBefore(optimistic, anchor);
    }
  }
}

// Attach the board-added system context returned by the coordinator-chat
// POST to the optimistic user bubble, so a still-running (202 pending) turn
// shows the same clean bubble + system note the transcript renders after
// reload instead of lacking the note until the upstream echo arrives.
function attachCoordinatorChatOptimisticSystemContext(context) {
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return;
  const optimistic = listEl.querySelector(":scope > .coordinator-chat-optimistic");
  if (!optimistic) return;
  const html = systemContextNoteHtml(context);
  if (!html) return;
  optimistic
    .querySelectorAll(":scope > .sv-system-context")
    .forEach((el) => el.remove());
  const host = document.createElement("div");
  host.innerHTML = html;
  const noteEl = host.firstElementChild;
  if (!noteEl) return;
  const body = optimistic.querySelector(".coordinator-chat-body");
  if (body && body.parentNode === optimistic) body.after(noteEl);
  else optimistic.appendChild(noteEl);
}

// Whitespace-normalized text used to match an optimistic chat bubble
// against its durable transcript echo on either chat surface.
function normalizeChatMatchText(value) {
  return String(value || "").replace(/\s+/g, " ").trim();
}

// Normalized texts of the optimistic user bubbles matching `selector`
// under `container`, extracted with `textOf`. Failed-send nodes are
// skipped: their retry UI owns them. Shared by both chat surfaces so a
// durable echo never replays the enter animation for text the user has
// already watched appear.
function optimisticUserTexts(container, selector, textOf) {
  if (!container || !selector) return [];
  return Array.from(container.querySelectorAll(selector))
    .filter((node) => !node.hasAttribute("data-chat-failed"))
    .map((node) => normalizeChatMatchText(textOf(node)))
    .filter(Boolean);
}

// Drop the optimistic user bubble only once a rendered user node already
// carries its text — before the server echo arrives it stays (the
// keep-optimistic pending-turn behaviour), after it goes so the same
// user message is not shown twice.
function dropCoordinatorChatOptimisticIfRepresented(listEl, userTexts) {
  const el = listEl || $("coordinator-chat-messages");
  if (!el) return;
  const optimistic = el.querySelector(":scope > .coordinator-chat-optimistic");
  if (!optimistic) return;
  const body = optimistic.querySelector(".coordinator-chat-body");
  const optimisticText = normalizeChatMatchText(body ? body.textContent : optimistic.textContent);
  if (!optimisticText) return;
  const represented = (userTexts || []).some((text) =>
    normalizeChatMatchText(text).includes(optimisticText)
  );
  if (represented) optimistic.remove();
}

// Normalized text of the optimistic user bubbles currently on screen.
// The durable echo that supersedes one of them must not replay its enter
// animation: the user already watched that message appear, so a second
// fade reads as a blink. Mirrors the text matching in
// dropCoordinatorChatOptimisticIfRepresented.
function coordinatorOptimisticUserTexts(listEl) {
  const el = listEl || $("coordinator-chat-messages");
  return optimisticUserTexts(el, ":scope > .coordinator-chat-optimistic", (node) => {
    const body = node.querySelector(".coordinator-chat-body");
    return body ? body.textContent : node.textContent;
  });
}

function setCoordinatorChatInterruptVisible(visible) {
  const btn = $("coordinator-chat-interrupt-btn");
  if (btn) btn.hidden = !visible;
}

function queueChatMessage(message, files, target) {
  // Capture project + coordinator session at submit time: a queued
  // flush must never be retargeted to a project selected later.
  const captured = target && target.projectId ? target : captureCoordinatorChatTarget();
  coordinatorChatQueue.push({
    id: newCoordinatorQueueEntryId(),
    message,
    files: files || [],
    projectId: captured.projectId,
    coordinatorSessionId: captured.coordinatorSessionId || null,
  });
  saveCoordinatorChatQueue();
  renderCoordinatorChatQueue();
}

async function sendCoordinatorChatMessage(message, files, target) {
  const captured = target && target.projectId ? target : captureCoordinatorChatTarget();
  const pid = captured.projectId;
  if (!pid) return false;
  // UI side-effects (optimistic bubble, typing, status, reloads) only
  // apply while the captured project is still the selected one. The
  // POST itself always goes to the captured project — switching away
  // and back must not retarget, drop, or resurrect UI for this send.
  const isCurrentTarget = () =>
    !!pid && !isAllProjectsView && String(pid) === String(currentProjectId || "");
  coordinatorChatSendInFlight = true;
  // Client-minted admission key for the optimistic bubble. It is re-keyed
  // to the durable server turn id as soon as the POST responds, so the
  // bubble can be reconciled (and survives a reload via the turn row).
  const optimisticKey = "local:" + newCoordinatorQueueEntryId();
  coordinatorChatPendingTurnId = optimisticKey;
  if (isCurrentTarget()) {
    setCoordinatorChatInterruptVisible(true);
    setCoordinatorChatStatus(true);
    clearCoordinatorLiveTurnMessages();
    appendOptimisticChatMessage(message, optimisticKey);
  }
  let turnId = "";
  let ok = false;
  // 202 pending: the turn is still running upstream (typically a
  // silent tool/command with no finalized reply text yet). The live
  // transcript streamed via chat_partial (running tool block plus any
  // preceding blocks) and the busy state must stay on screen until
  // the reconciler publishes the finalized chat_message — clearing
  // provisional UI here is what made the turn look stopped/blank.
  let chatPending = false;
  if (isCurrentTarget()) clearChatFailedSend("coordinator");
  try {
    const payload = { message };
    if (files && files.length) payload.files = files;
    const result = await fetchJson(
      `/api/projects/${pid}/coordinator-chat`,
      jsonOptions("POST", payload)
    );
    ok = true;
    chatPending = !!(result && result.status === "pending");
    if (isCurrentTarget()) {
      attachCoordinatorChatOptimisticSystemContext(
        (result && (result.system_context || result.systemContext)) || ""
      );
    }
    // Durable admission id: the board turn id (always present) or the
    // upstream message id it recorded. Keying the optimistic node by it
    // lets the durable echo replace the bubble instead of duplicating it.
    turnId = result && result.turn_id ? String(result.turn_id) : "";
    if (turnId) {
      // Only claim the pending-turn slot for a still-selected target:
      // overwriting it after a switch would clobber the new project's
      // restored pending turn id with this send's stale turn id.
      if (isCurrentTarget()) {
        coordinatorChatPendingTurnId = "turn:" + turnId;
      }
      rekeyCoordinatorChatOptimistic(optimisticKey, "turn:" + turnId);
    }
    if (chatPending && isCurrentTarget()) {
      coordinatorChatPendingTurn = true;
    }
    // Clear only the captured target's draft (unless the user has
    // typed a follow-up into the still-selected project's composer
    // while this send was in flight).
    const composerInput = $("coordinator-chat-input");
    if (!isCurrentTarget() || !composerInput || !composerInput.value) {
      clearChatDraft(coordinatorDraftKey(pid, captured.coordinatorSessionId));
    }
    if (!chatPending && isCurrentTarget()) {
      // Both messages are persisted server-side now; reload history to
      // reconcile without duplicates. Keep the optimistic/provisional
      // nodes on screen until the reload render supersedes them (clearing
      // them before the fetch resolves flashes the sent message away and
      // leaves a gap until the persisted echo renders).
      await loadCoordinatorChat(pid).catch(() => {});
      if (isCurrentTarget()) {
        await loadBoard(pid);
        await loadCoordinatorStatus();
      }
    }
  } catch (e) {
    chatPending = false;
    // Rejection rolls the optimistic bubble back (never leave a phantom
    // user message behind) before restoring history. Only clear the
    // pending-turn id while it is still this send's optimistic key —
    // after a project switch it may belong to the new project's turn.
    if (coordinatorChatPendingTurnId === optimisticKey) {
      coordinatorChatPendingTurnId = null;
    }
    removeCoordinatorChatOptimistic(optimisticKey);
    if (isCurrentTarget()) {
      coordinatorChatPendingTurn = false;
      clearCoordinatorChatProvisional();
      setMessage("Coordinator Chat failed: " + e.message);
      await loadCoordinatorChat(pid).catch(() => {});
      showChatFailedSend("coordinator", {
        kind: "send",
        text: message,
        files: files || [],
        target: captured,
      }, "Coordinator Chat failed: " + e.message);
      const composerInput = $("coordinator-chat-input");
      if (composerInput && !composerInput.value) composerInput.value = message;
      if (pendingChatAttachments.length === 0 && files && files.length) {
        pendingChatAttachments = files.slice();
        renderChatAttachmentChips();
      }
      saveCoordinatorDraft();
    }
  } finally {
    if (chatPending && isCurrentTarget()) {
      // Still running upstream: keep the send marked in flight and
      // the status/interrupt visible. handleCoordinatorChatMessageEvent
      // clears this when the finalized chat_message arrives.
      coordinatorChatSendInFlight = true;
      setCoordinatorChatInterruptVisible(true);
      setCoordinatorChatStatus(true);
      updateCoordinatorComposerState();
    } else {
      // Settle the busy flags only while this send still owns them:
      // if the user switched projects and the new project's surface
      // restored its own pending turn in the meantime, this stale
      // finally must not clear that project's in-flight state.
      const ownsBusyState =
        coordinatorChatPendingTurnId === optimisticKey ||
        (!!turnId && coordinatorChatPendingTurnId === "turn:" + turnId);
      if (isCurrentTarget() || ownsBusyState) {
        coordinatorChatSendInFlight = false;
        coordinatorChatPendingTurnId = null;
      }
      if (isCurrentTarget()) {
        setCoordinatorChatInterruptVisible(false);
        if (!coordinatorChatQueue.length && !coordinatorChatPendingTurn) {
          setCoordinatorChatStatus(false);
        }
        updateCoordinatorComposerState();
      }
    }
  }
  // Flush the next queued message regardless of this send's outcome,
  // to ITS captured target — unless this turn is still running
  // upstream (pending), in which case the queue flushes when the
  // turn actually completes.
  if (coordinatorChatQueue.length > 0 && !coordinatorChatPendingTurn) {
    const next = coordinatorChatQueue.shift();
    saveCoordinatorChatQueue();
    renderCoordinatorChatQueue();
    await sendCoordinatorChatMessage(next.message, next.files, next);
  }
  return ok;
}

function updateCoordinatorComposerState() {
  const input = $("coordinator-chat-input");
  const sendBtn = $("coordinator-chat-send-btn");
  if (sendBtn) {
    const hasText = input && input.value.trim();
    sendBtn.disabled = !hasText && pendingChatAttachments.length === 0;
    // While busy (an in-flight POST or a restored pending turn) the
    // button queues instead of refusing to send.
    const busy = coordinatorChatSendInFlight || coordinatorChatPendingTurn;
    sendBtn.textContent = busy ? "Queue" : "Send";
  }
}

function restoreCoordinatorDraft() {
  const input = $("coordinator-chat-input");
  if (!input) return;
  const key = coordinatorDraftKey();
  if (!key) return;
  const draft = loadChatDraft(key);
  if (!input.value && draft.text) input.value = draft.text;
  if (pendingChatAttachments.length === 0 && draft.attachments.length > 0) {
    pendingChatAttachments = draft.attachments;
    renderChatAttachmentChips();
  }
  updateCoordinatorComposerState();
  applyChatShellModeUi("coordinator");
}

function saveCoordinatorDraft() {
  const input = $("coordinator-chat-input");
  saveChatDraft(coordinatorDraftKey(), input ? input.value : "", pendingChatAttachments);
  updateCoordinatorComposerState();
  applyChatShellModeUi("coordinator");
}

async function submitCoordinatorChatForm() {
  if (!currentProjectId || isAllProjectsView) {
    setMessage("Select a project first (Coordinator Chat is per-project, not available in the All projects view).");
    return;
  }
  // Snapshot the destination before touching the composer: everything
  // below (queue, send, failure-restore) belongs to this project.
  const target = captureCoordinatorChatTarget();
  const input = $("coordinator-chat-input");
  const message = input ? input.value.trim() : "";
  if (!message) return;
  const shellState = chatShellModeState(message, { readOnly: false });
  if (shellState.shell) {
    if (!shellState.canExecute) return;
    await executeChatShellCommand("coordinator", shellState.command);
    return;
  }
  const historyKey = chatPromptHistoryKey({
    surface: "coordinator",
    projectId: target.projectId,
    coordinatorSessionId: target.coordinatorSessionId,
  });
  if (historyKey) {
    recordChatPromptHistory(historyKey, message);
    resetChatPromptHistoryState("coordinator");
  }
  const files = pendingChatAttachments.slice();
  // Slash commands route to the command endpoint (known names only);
  // unknown ones are explained and the draft is kept.
  const slash = parseChatSlashCommand(message);
  if (slash) {
    const dispatched = await submitChatSlashCommand("coordinator", slash, files);
    if (dispatched) {
      pendingChatAttachments = [];
      renderChatAttachmentChips();
      saveCoordinatorDraft();
      updateCoordinatorComposerState();
    }
    return;
  }
  clearChatCommandOutput("coordinator");
  if (input) input.value = "";
  pendingChatAttachments = [];
  renderChatAttachmentChips();
  const attachInput = $("chat-attach-input");
  if (attachInput) attachInput.value = "";
  updateCoordinatorComposerState();
  // While a send is in flight (or a durable turn is still pending),
  // queue instead of disabling the form; queued messages flush
  // sequentially on completion.
  if (coordinatorChatSendInFlight || coordinatorChatPendingTurn) {
    queueChatMessage(message, files, target);
    return;
  }
  const ok = await sendCoordinatorChatMessage(message, files, target);
  if (!ok && String(target.projectId) === String(currentProjectId || "") && !isAllProjectsView) {
    // Failed sends restore the draft so no text/attachments are lost —
    // but only into the SAME project's composer. If the user switched
    // projects while this was sending, resurrecting the text here
    // would put project A's message in project B's composer.
    if (input && !input.value) input.value = message;
    pendingChatAttachments = files;
    renderChatAttachmentChips();
    saveCoordinatorDraft();
  }
  if (input && String(target.projectId) === String(currentProjectId || "") && !isAllProjectsView) input.focus();
}

async function resendChatMessage(text) {
  const message = String(text || "").trim();
  if (!message || !currentProjectId || isAllProjectsView) return;
  const target = captureCoordinatorChatTarget();
  if (coordinatorChatSendInFlight || coordinatorChatPendingTurn) {
    queueChatMessage(message, [], target);
    return;
  }
  await sendCoordinatorChatMessage(message, [], target);
}

// Shared attachment-chip renderer (chat parity 2/6 + 5/6): used by both
// the coordinator composer and the session composer.
function renderChatAttachmentChipsFor(containerId, attachments, onRemove) {
  const container = containerId ? $(containerId) : null;
  if (!container) return;
  container.innerHTML = "";
  (attachments || []).forEach((attachment, index) => {
    const chip = document.createElement("span");
    chip.className = "badge chat-attach-chip";
    chip.textContent = attachment.name || "attachment";
    const removeBtn = document.createElement("button");
    removeBtn.type = "button";
    removeBtn.textContent = "×";
    removeBtn.setAttribute("aria-label", "Remove attachment " + (attachment.name || ""));
    removeBtn.addEventListener("click", () => {
      if (onRemove) onRemove(index);
    });
    chip.appendChild(document.createTextNode(" "));
    chip.appendChild(removeBtn);
    container.appendChild(chip);
  });
}

function renderChatAttachmentChips() {
  renderChatAttachmentChipsFor("chat-attach-chips", pendingChatAttachments, (index) => {
    pendingChatAttachments.splice(index, 1);
    renderChatAttachmentChips();
    saveCoordinatorDraft();
  });
}

function renderSessionAttachmentChips() {
  renderChatAttachmentChipsFor("session-chat-attach-chips", pendingSessionAttachments, (index) => {
    pendingSessionAttachments.splice(index, 1);
    renderSessionAttachmentChips();
    saveSessionDraft();
  });
}

function saveSessionDraft() {
  const input = $("session-chat-input");
  saveChatDraft(sessionDraftKey(), input ? input.value : "", pendingSessionAttachments);
  updateSessionComposerState();
  applyChatShellModeUi("session");
}

function restoreSessionDraft() {
  const input = $("session-chat-input");
  const key = sessionDraftKey();
  if (!key) return;
  const draft = loadChatDraft(key);
  if (input) input.value = draft.text || "";
  pendingSessionAttachments = draft.attachments;
  renderSessionAttachmentChips();
  updateSessionComposerState();
  applyChatShellModeUi("session");
}

async function handleSessionAttachmentSelection(fileList) {
  const files = Array.from(fileList || []);
  for (const file of files) {
    try {
      pendingSessionAttachments.push(await readChatAttachmentFile(file));
    } catch (e) {
      setMessage("Failed to attach " + (file.name || "file") + ": " + e.message);
    }
  }
  renderSessionAttachmentChips();
  saveSessionDraft();
}

function readChatAttachmentFile(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const result = String(reader.result || "");
      const comma = result.indexOf(",");
      const data_base64 = comma >= 0 ? result.slice(comma + 1) : result;
      resolve({
        name: file.name || "attachment",
        mime: file.type || "application/octet-stream",
        data_base64,
      });
    };
    reader.onerror = () => reject(reader.error || new Error("failed to read file"));
    reader.readAsDataURL(file);
  });
}

async function handleChatAttachmentSelection(fileList) {
  const files = Array.from(fileList || []);
  for (const file of files) {
    try {
      pendingChatAttachments.push(await readChatAttachmentFile(file));
    } catch (e) {
      setMessage("Failed to attach " + (file.name || "file") + ": " + e.message);
    }
  }
  renderChatAttachmentChips();
  saveCoordinatorDraft();
}

function handleCoordinatorChatPartial(data) {
  if (!coordinatorChatMatchesCurrentProject(data)) return;
  if (
    data.coordinator_session_id &&
    activeCoordinatorSessionId &&
    String(data.coordinator_session_id) !== String(activeCoordinatorSessionId)
  ) {
    return;
  }
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return;
  // Live tool/reasoning/step progress: render the streamed new
  // assistant items through the shared session transcript renderer
  // into a live holder after the optimistic user bubble (history
  // above is untouched). Falls back to the text typing bubble only
  // for legacy partials with no parts/messages.
  const liveItems = Array.isArray(data.messages) && data.messages.length ? data.messages : null;
  const liveParts = Array.isArray(data.parts) && data.parts.length ? data.parts : null;
  if (liveItems || liveParts) {
    if (liveItems) {
      liveItems.forEach((item) => noteCoordinatorLiveTurnMessage(item && item.id));
    }
    const stickToBottom = updateChatNearBottom(listEl);
    listEl
      .querySelectorAll(":scope > .coordinator-chat-typing")
      .forEach((el) => el.remove());
    let liveEl = listEl.querySelector(":scope > .coordinator-chat-live-transcript");
    if (!liveEl) {
      liveEl = document.createElement("div");
      liveEl.className = "coordinator-chat-live-transcript";
      liveEl.setAttribute("data-chat-preserve", "true");
      liveEl.dataset.liveCoordinatorTranscript = "true";
      listEl.appendChild(liveEl);
    }
    let items = liveItems || [{ id: "live-partial", type: "assistant", content: liveParts }];
    if (liveItems) {
      items = liveItems.filter((item) => !chatLiveItemRepresented(item));
      if (!items.length) {
        // Everything the partial carries is already on screen in the main
        // transcript: keep the holder out instead of duplicating it for one
        // frame and yanking it away on the next event.
        listEl
          .querySelectorAll(":scope > .coordinator-chat-live-transcript")
          .forEach((holder) => holder.remove());
        return;
      }
    }
    renderChatMessages(items, liveEl, { surface: "coordinator" });
    const liveActivityParts = [];
    items.forEach((item) => {
      (transcriptMessageParts(item) || []).forEach((part) => liveActivityParts.push(part));
    });
    setCoordinatorChatStatus(true, chatActivityLabelFromParts(liveActivityParts));
    positionCoordinatorOptimisticBubble(listEl);
    if (stickToBottom) listEl.scrollTop = listEl.scrollHeight;
    return;
  }
  showCoordinatorChatTyping(data.text || "");
}

function handleCoordinatorChatMessageEvent(data) {
  if (!coordinatorChatMatchesCurrentProject(data)) return;
  // The POST publishes the board-added context as soon as the upstream
  // prompt is accepted; attach it to the optimistic bubble immediately so a
  // still-running turn already shows the system note before the transcript
  // reload/final response arrives.
  if (data && (data.system_context || data.systemContext)) {
    attachCoordinatorChatOptimisticSystemContext(
      data.system_context || data.systemContext
    );
  }
  if (coordinatorChatReloadTimer) clearTimeout(coordinatorChatReloadTimer);
  const pid = currentProjectId;
  coordinatorChatReloadTimer = setTimeout(async () => {
    coordinatorChatReloadTimer = null;
    // While our own send is in flight the POST completion handler
    // reconciles the list; reloading here would clobber the
    // provisional typing bubble. A pending turn is the exception:
    // its POST already returned 202, so this finalized chat_message
    // (published by the reconciler) is the completion signal that
    // clears the pending/live state and returns the surface to idle.
    if (coordinatorChatSendInFlight && !coordinatorChatPendingTurn) return;
    const wasPending = coordinatorChatPendingTurn;
    if (wasPending) {
      // Clear the busy flags but keep the provisional/optimistic/live UI:
      // the reload below renders the persisted turn and supersedes them in
      // one frame, so there is no blank/flash gap mid-fetch.
      coordinatorChatPendingTurn = false;
      coordinatorChatSendInFlight = false;
      coordinatorChatPendingTurnId = null;
      clearCoordinatorLiveTurnMessages();
    }
    await loadCoordinatorChat(pid).catch(() => {});
    if (wasPending) {
      if (!coordinatorChatQueue.length) {
        setCoordinatorChatStatus(false);
        setCoordinatorChatInterruptVisible(false);
      }
      updateCoordinatorComposerState();
      if (coordinatorChatQueue.length > 0) {
        const next = coordinatorChatQueue.shift();
        saveCoordinatorChatQueue();
        renderCoordinatorChatQueue();
        await sendCoordinatorChatMessage(next.message, next.files, next);
      }
    }
  }, 250);
}

// Restore the server-backed pending turn after a reload/reconnect: the
// durable `turns` array from the messages endpoint is the source of truth
// for the busy state, Stop button and pending user bubble. Keyed by the
// turn id so it reconciles with the durable echo instead of duplicating it.
function restoreCoordinatorChatTurnState(turns, userTexts) {
  const list = Array.isArray(turns) ? turns : [];
  const pending = list.filter(
    (turn) =>
      turn &&
      ["pending", "partial", "finalizing"].indexOf(String(turn.status || "")) !== -1
  );
  if (!pending.length) {
    // No durable pending turn: only clear state this function owns (never
    // a live in-flight POST, whose finally handler settles it).
    clearCoordinatorLiveTurnMessages();
    if (!coordinatorChatSendInFlight) {
      coordinatorChatPendingTurn = false;
      coordinatorChatPendingTurnId = null;
      setCoordinatorChatInterruptVisible(false);
      setCoordinatorChatStatus(false);
      updateCoordinatorComposerState();
    }
    return;
  }
  const turn = pending[pending.length - 1];
  coordinatorChatPendingTurn = true;
  coordinatorChatSendInFlight = true;
  coordinatorChatPendingTurnId = "turn:" + String(turn.id || turn.user_message_id || "");
  setCoordinatorChatInterruptVisible(true);
  setCoordinatorChatStatus(true);
  updateCoordinatorComposerState();
  const body = turn.user_message_body;
  if (!body) return;
  const key = coordinatorChatPendingTurnId;
  const already = coordinatorOptimisticNodes().some(
    (el) => el.dataset.chatKey === key
  );
  if (already) return;
  appendOptimisticChatMessage(body, key);
  // The stored/transcript echo may already represent this text: drop the
  // restored bubble in that case (same rule as a live optimistic node).
  dropCoordinatorChatOptimisticIfRepresented($("coordinator-chat-messages"), userTexts || []);
  positionCoordinatorOptimisticBubble($("coordinator-chat-messages"));
}

// Render the additive `turns` array returned by the messages endpoint:
// one node per non-completed turn, after the transcript/stored messages,
// so reloading mid-turn shows the coordinator's progress instead of a
// hanging user message. Repeated reloads replace the turn nodes (never
// duplicate them). Failed turns render their error safely and offer a
// Retry control that resets the turn server-side and reloads the chat
// for the captured project id.
function renderCoordinatorChatTurns(listEl, pid, turns) {
  if (!listEl) return;
  listEl
    .querySelectorAll(":scope > .coordinator-chat-turn")
    .forEach((el) => el.remove());
  const list = Array.isArray(turns) ? turns : [];
  if (!list.length) return;
  const anchor = listEl.querySelector(":scope > [data-chat-preserve]");
  for (const turn of list) {
    if (!turn || !turn.id) continue;
    const el = document.createElement("div");
    el.className = "coordinator-chat-turn";
    el.setAttribute("data-turn-status", turn.status);
    const meta = document.createElement("div");
    meta.className = "coordinator-chat-meta coordinator-chat-turn-meta";
    meta.textContent = "Coordinator turn · " + (turn.status || "");
    el.appendChild(meta);
    const body = document.createElement("div");
    body.className = "coordinator-chat-body coordinator-chat-turn-body";
    if (turn.status === "failed") {
      body.classList.add("is-error");
      body.textContent = turn.error || "Coordinator turn failed.";
      el.appendChild(body);
      const retryBtn = document.createElement("button");
      retryBtn.type = "button";
      retryBtn.className = "coordinator-chat-turn-retry";
      retryBtn.textContent = "Retry";
      retryBtn.addEventListener("click", async () => {
        retryBtn.disabled = true;
        try {
          await fetchJson(
            `/api/projects/${pid}/coordinator-chat/turns/${turn.id}/retry`,
            jsonOptions("POST", {})
          );
        } catch (e) {
          setMessage("Failed to retry Coordinator turn: " + e.message);
        }
        await loadCoordinatorChat(pid).catch(() => {});
      });
      el.appendChild(retryBtn);
    } else {
      const text = String(turn.reply_text || "").trim();
      if (text) {
        body.innerHTML = chatMessageHtml(text);
      } else {
        body.textContent = "Coordinator is working…";
      }
      el.appendChild(body);
    }
    if (anchor) listEl.insertBefore(el, anchor);
    else listEl.appendChild(el);
  }
  positionCoordinatorOptimisticBubble(listEl);
}

function coordinatorInboxActiveItems() {
  return coordinatorChatInboxItems.filter((item) => {
    const status = String((item && item.status) || "").toLowerCase();
    return ["cancelled", "canceled", "completed", "failed", "done"].indexOf(status) === -1;
  });
}

async function refreshCoordinatorChatInbox(projectId) {
  const pid = projectId || currentProjectId;
  if (!pid || isAllProjectsView) return;
  if (String(pid) !== String(currentProjectId || "")) return;
  // Capture the target this fetch belongs to: the returned items are tagged
  // with it so they only ever render in that project/session's composer.
  const capturedCoordinatorSessionId = activeCoordinatorSessionId || null;
  try {
    const data = await fetchJson(`/api/projects/${pid}/coordinator-chat/inbox`);
    if (String(pid) !== String(currentProjectId || "") || isAllProjectsView) return;
    coordinatorChatInboxItems = Array.isArray(data && data.items) ? data.items : [];
    coordinatorChatInboxProjectId = pid;
    coordinatorChatInboxCoordinatorSessionId = capturedCoordinatorSessionId;
    coordinatorChatInboxSessionId = (data && data.session_id) || null;
  } catch (e) {
    // A failed fetch for a project that is no longer selected must not
    // overwrite the new project's inbox globals (same staleness rule as
    // the success path above).
    if (String(pid) !== String(currentProjectId || "") || isAllProjectsView) return;
    // An older upstream (or a transient proxy failure) must not break the
    // chat: keep the local queue authoritative when the inbox is unknown.
    coordinatorChatInboxItems = [];
    coordinatorChatInboxProjectId = pid;
    coordinatorChatInboxCoordinatorSessionId = capturedCoordinatorSessionId;
    coordinatorChatInboxSessionId = null;
  }
  renderCoordinatorChatQueue();
  const hasInbox = coordinatorInboxActiveItems().length > 0;
  if (hasInbox) {
    // Inbox items mean upstream still has queued work: show the busy
    // state and Stop, and let the composer queue (it checks the pending
    // flag too). The POST/turn handlers own the in-flight flag.
    coordinatorChatPendingTurn = true;
    setCoordinatorChatInterruptVisible(true);
    setCoordinatorChatStatus(true);
  } else if (!coordinatorChatSendInFlight && !coordinatorChatPendingTurnId) {
    coordinatorChatPendingTurn = false;
    setCoordinatorChatInterruptVisible(false);
    setCoordinatorChatStatus(false);
  }
  updateCoordinatorComposerState();
}

async function cancelCoordinatorInboxItem(itemId) {
  const pid = currentProjectId;
  if (!pid || !itemId) return;
  try {
    await fetchJson(
      `/api/projects/${pid}/coordinator-chat/inbox/${encodeURIComponent(itemId)}/cancel`,
      jsonOptions("POST", {})
    );
    setMessage("Cancelled queued coordinator message.");
  } catch (e) {
    setMessage("Failed to cancel queued message: " + e.message);
  }
  await refreshCoordinatorChatInbox(pid).catch(() => {});
}

// Upstream `session.inbox.*` events carry no transcript part; they only
// change the server-backed queue. Refresh the inbox (and with it the
// pending/Stop state) instead of feeding them to the part reducer.
function handleCoordinatorInboxEvent(data) {
  const eventType = String((data && data.event_type) || "");
  if (eventType.indexOf("session.inbox.") !== 0) return false;
  if (
    coordinatorUpstreamSessionId &&
    chatStreamMatchesSession(data, coordinatorUpstreamSessionId)
  ) {
    const pid = currentProjectId;
    if (pid && !isAllProjectsView) refreshCoordinatorChatInbox(pid).catch(() => {});
  }
  return true;
}

function populateCoordinatorChatSessionSelect(sessions, activeId) {
  const select = $("coordinator-chat-session-select");
  if (!select) return;
  const all = Array.isArray(sessions) ? sessions : [];
  const wanted = activeId || (all.find((s) => s && s.is_active) || {}).id || "";
  const filterText = String(coordinatorChatSessionFilter || "").trim().toLowerCase();
  const list = filterText
    ? all.filter((session) => {
        if (!session) return false;
        return [session.title, session.label, session.preview]
          .filter((value) => value != null && value !== "")
          .map((value) => String(value).toLowerCase())
          .some((value) => value.includes(filterText));
      })
    : all;
  select.innerHTML = "";
  if (!all.length) {
    const opt = document.createElement("option");
    opt.value = "";
    opt.textContent = "No session yet";
    opt.disabled = true;
    select.appendChild(opt);
    select.value = "";
    return;
  }
  let selectedSeen = false;
  for (const session of list) {
    const opt = document.createElement("option");
    opt.value = session.id || "";
    const label = session.label || session.title || "Session";
    const count =
      typeof session.message_count === "number" ? session.message_count : null;
    opt.textContent = count === null ? String(label) : `${label} (${count})`;
    if (session.preview) opt.title = String(session.preview);
    if (opt.value === wanted) selectedSeen = true;
    select.appendChild(opt);
  }
  if (wanted && !selectedSeen) {
    const activeSession = all.find((s) => s && String(s.id || "") === String(wanted));
    const opt = document.createElement("option");
    opt.value = wanted;
    opt.textContent =
      (activeSession && (activeSession.label || activeSession.title)) || "Session";
    select.appendChild(opt);
  }
  select.value = wanted || (list[0] && list[0].id) || "";
}

async function renameCoordinatorChatSession(localId) {
  if (!currentProjectId || isAllProjectsView) {
    setMessage("Select a project first.");
    return false;
  }
  const pid = currentProjectId;
  const targetId = String(localId || activeCoordinatorSessionId || "").trim();
  if (!targetId) {
    setMessage("Select a coordinator session to rename.");
    return false;
  }
  const existing = (Array.isArray(coordinatorChatSessions) ? coordinatorChatSessions : [])
    .find((s) => s && String(s.id || "") === targetId);
  const entered = prompt(
    "Rename coordinator session",
    (existing && existing.title) || ""
  );
  if (entered === null) return false;
  const title = String(entered).trim();
  if (!title) {
    setMessage("Coordinator session title cannot be empty.");
    return false;
  }
  try {
    const result = await fetchJson(
      `/api/projects/${pid}/coordinator-chat/sessions/${encodeURIComponent(targetId)}`,
      jsonOptions("PATCH", { title })
    );
    if (!coordinatorChatIsCurrent(pid)) return false;
    if (result && result.upstream_synced === false) {
      setMessage(
        "Session renamed locally; " +
          (result.upstream_note || "upstream title not synced.")
      );
    } else {
      setMessage("Coordinator session renamed.");
    }
    await loadCoordinatorChat(pid);
    return true;
  } catch (e) {
    if (coordinatorChatIsCurrent(pid)) {
      setMessage("Failed to rename coordinator session: " + e.message);
      await loadCoordinatorChat(pid).catch(() => {});
    }
    return false;
  }
}

async function archiveCoordinatorChatSession(localId) {
  if (!currentProjectId || isAllProjectsView) {
    setMessage("Select a project first.");
    return false;
  }
  const pid = currentProjectId;
  const targetId = String(localId || activeCoordinatorSessionId || "").trim();
  if (!targetId) {
    setMessage("Select a coordinator session to archive.");
    return false;
  }
  if (coordinatorChatSendInFlight) {
    setMessage("Wait for the current Coordinator Chat message to finish before archiving a session.");
    return false;
  }
  if (
    !confirm(
      "Archive this coordinator session? It will be hidden from the session list."
    )
  ) {
    return false;
  }
  try {
    const result = await fetchJson(
      `/api/projects/${pid}/coordinator-chat/sessions/${encodeURIComponent(targetId)}`,
      jsonOptions("DELETE")
    );
    if (!coordinatorChatIsCurrent(pid)) return false;
    if (result && result.upstream_synced === false) {
      setMessage(
        "Session archived locally; " +
          (result.upstream_note || "upstream archive not synced.")
      );
    } else {
      setMessage("Coordinator session archived.");
    }
    await loadCoordinatorChat(pid);
    return true;
  } catch (e) {
    if (coordinatorChatIsCurrent(pid)) {
      setMessage("Failed to archive coordinator session: " + e.message);
      await loadCoordinatorChat(pid).catch(() => {});
    }
    return false;
  }
}

function stashCoordinatorDraftAndClearComposer() {
  saveCoordinatorDraft();
  const input = $("coordinator-chat-input");
  if (input) input.value = "";
  pendingChatAttachments = [];
  renderChatAttachmentChips();
  updateCoordinatorComposerState();
}

// Project-switch hygiene for coordinator chat. MUST run before
// currentProjectId / isAllProjectsView are reassigned: it stashes the
// composer draft + attachments under the OLD project+session, then
// clears composer, attachments, transcript and session globals so
// nothing typed for one project is visible — or sendable — in another.
// It also bumps the generation so any in-flight loadCoordinatorChat
// for the old project drops its late results instead of rendering
// them over the new project. From the All-projects view there is no
// project draft to stash (it was stashed on entry), but the composer
// is still cleared so no text can leak into the next project.
function beginCoordinatorChatProjectSwitch() {
  coordinatorChatGeneration += 1;
  resetChatPromptHistoryState("coordinator");
  if (coordinatorChatReloadTimer) {
    clearTimeout(coordinatorChatReloadTimer);
    coordinatorChatReloadTimer = null;
  }
  // A pending turn belongs to the old project's surface; abandoning it
  // must also release the busy flag it kept set, before the composer
  // stash/clear below reads it — otherwise the new project's surface is
  // stuck "Queue" forever. Only a pending turn is cleared here: a
  // normal in-flight POST (pendingTurn false) still owns the flag and
  // its finally settles/flushes it for its captured target.
  const abandoningPendingTurn = coordinatorChatPendingTurn;
  coordinatorChatPendingTurn = false;
  coordinatorChatPendingTurnId = null;
  coordinatorChatInboxItems = [];
  coordinatorChatInboxProjectId = null;
  coordinatorChatInboxCoordinatorSessionId = null;
  coordinatorChatInboxSessionId = null;
  if (abandoningPendingTurn) {
    coordinatorChatSendInFlight = false;
  }
  if (currentProjectId && !isAllProjectsView) {
    stashCoordinatorDraftAndClearComposer();
  } else {
    const input = $("coordinator-chat-input");
    if (input) input.value = "";
    pendingChatAttachments = [];
    renderChatAttachmentChips();
    updateCoordinatorComposerState();
  }
  activeCoordinatorSessionId = null;
  coordinatorChatSessions = [];
  // Drop the coordinator surface's live stream cache (transcript, reducer
  // state and upstream session id) so no event from the old project can
  // merge into the new project's transcript.
  resetChatStreamCaches("coordinator");
  const select = $("coordinator-chat-session-select");
  if (select) select.innerHTML = "";
  const listEl = $("coordinator-chat-messages");
  if (listEl) listEl.innerHTML = "";
  setCoordinatorChatInterruptVisible(false);
  setCoordinatorChatStatus(false);
  // Re-scope the queued chips immediately: the old project's entries and
  // inbox items must not stay visible in the new project's composer while
  // its chat loads (they remain queued for their own targets).
  renderCoordinatorChatQueue();
}

async function activateCoordinatorChatSession(localId) {
  if (!currentProjectId || isAllProjectsView || !localId) return false;
  if (String(localId) === String(activeCoordinatorSessionId || "")) return false;
  if (coordinatorChatSendInFlight) {
    setMessage("Wait for the current Coordinator Chat message to finish before switching sessions.");
    populateCoordinatorChatSessionSelect(
      coordinatorChatSessions,
      activeCoordinatorSessionId
    );
    return false;
  }
  const pid = currentProjectId;
  stashCoordinatorDraftAndClearComposer();
  resetChatPromptHistoryState("coordinator");
  resetChatStreamCaches("coordinator");
  clearCoordinatorChatProvisional();
  // The old session's inbox items must not render in the new session; the
  // load below refreshes the inbox for the newly active session.
  coordinatorChatInboxItems = [];
  coordinatorChatInboxProjectId = null;
  coordinatorChatInboxCoordinatorSessionId = null;
  coordinatorChatInboxSessionId = null;
  renderCoordinatorChatQueue();
  try {
    await fetchJson(
      `/api/projects/${pid}/coordinator-chat/sessions/${encodeURIComponent(localId)}/activate`,
      jsonOptions("POST", {})
    );
    if (!coordinatorChatIsCurrent(pid)) return false;
    await loadCoordinatorChat(pid);
    if (coordinatorChatIsCurrent(pid)) setMessage("Switched coordinator chat session.");
    return true;
  } catch (e) {
    if (coordinatorChatIsCurrent(pid)) {
      setMessage("Failed to switch coordinator chat session: " + e.message);
      await loadCoordinatorChat(pid).catch(() => {});
    }
    return false;
  }
}

// Load one older page of the coordinator transcript (called when the
// messages list is scrolled near the top). Merges into the live transcript,
// dedupes by id and keeps the scroll anchor in place.
async function loadOlderCoordinatorTranscript() {
  if (coordinatorChatLoadingOlder || !coordinatorChatNextCursor) return;
  const pid = currentProjectId;
  if (!pid || isAllProjectsView) return;
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return;
  const cursor = coordinatorChatNextCursor;
  const generation = coordinatorChatGeneration;
  coordinatorChatLoadingOlder = true;
  try {
    const prevTop = listEl.scrollTop;
    const prevHeight = listEl.scrollHeight;
    const page = await fetchJson(
      `/api/projects/${pid}/coordinator-chat/transcript?limit=${CHAT_OLDER_PAGE_LIMIT}&cursor=${encodeURIComponent(cursor)}`
    );
    if (!coordinatorChatIsCurrent(pid, generation)) return;
    coordinatorChatNextCursor = chatPageNextCursor(page);
    coordinatorTranscriptMessages = mergeOlderTranscriptMessages(
      coordinatorTranscriptMessages,
      transcriptPageMessages(page)
    );
    renderSessionTranscript(coordinatorTranscriptMessages, listEl, {
      session_id: coordinatorUpstreamSessionId,
    });
    listEl.scrollTop = prependScrollTop(prevTop, prevHeight, listEl.scrollHeight);
  } catch (e) {
    if (coordinatorChatIsCurrent(pid)) {
      setMessage("Failed to load older Coordinator Chat messages: " + e.message);
    }
  } finally {
    coordinatorChatLoadingOlder = false;
  }
}

async function loadCoordinatorChat(projectId) {
  // The optional second argument reuses the initial provider/model request.
  const providersModelsPromise = arguments.length > 1 ? arguments[1] : null;
  const pid = projectId || currentProjectId;
  if (!pid) return;
  // Never load into the All-projects view, and never for a project
  // that is no longer selected (a stale caller from before a switch).
  if (isAllProjectsView || String(pid) !== String(currentProjectId || "")) return;
  // Capture a generation: starting this load (or a project switch)
  // invalidates every older load. After EVERY await below, a stale
  // load must drop its results — a late response for project A must
  // never render into, or populate globals for, project B.
  const generation = ++coordinatorChatGeneration;
  const isCurrent = () => coordinatorChatIsCurrent(pid, generation);
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return;
  clearChatError("coordinator");
  let loadFailed = false;
  // Watermark at load start: live events arriving during the awaits
  // below merge into coordinatorTranscriptMessages and must survive
  // the fetched snapshot (see mergeChatLiveArrivals). Recaptured when
  // `/messages` detects a new upstream session below, so the new
  // session's during-fetch arrivals are not dropped as a stale epoch.
  let streamWatermark = captureChatStreamWatermark(
    coordinatorTranscriptMessages,
    coordinatorStreamState
  );
  bindLoadOlderOnScroll(listEl, loadOlderCoordinatorTranscript);
  let chatSessionId = "";
  let storedMessages = [];
  let storedTurns = [];
  try {
    const data = await fetchJson(`/api/projects/${pid}/coordinator-chat/messages`);
    if (!isCurrent()) return;
    chatSessionId = (data && data.session_id) || "";
    if (String(chatSessionId || "") !== String(coordinatorUpstreamSessionId || "")) {
      coordinatorStreamState = chatStreamStateForSession(
        coordinatorStreamState,
        chatSessionId
      );
      coordinatorTranscriptMessages = [];
      clearCoordinatorChatProvisional();
      // The old watermark/baseline describe the previous session; recapture
      // for the reset session so live events for the NEW session arriving
      // during the transcript fetch survive the session-switch reload.
      streamWatermark = captureChatStreamWatermark(
        coordinatorTranscriptMessages,
        coordinatorStreamState
      );
    }
    coordinatorUpstreamSessionId = chatSessionId;
    storedMessages = asArray(data, ["messages"]);
    storedTurns = data && Array.isArray(data.turns) ? data.turns : [];
    coordinatorChatSessions =
      data && Array.isArray(data.sessions) ? data.sessions : [];
    activeCoordinatorSessionId =
      (data && (data.active_coordinator_session_id || data.coordinator_session_id)) || null;
    populateCoordinatorChatSessionSelect(
      coordinatorChatSessions,
      activeCoordinatorSessionId
    );
  } catch (e) {
    if (!isCurrent()) return;
    loadFailed = true;
    coordinatorUpstreamSessionId = "";
    coordinatorStreamState = chatStreamStateInit("", "");
    coordinatorTranscriptMessages = [];
    setMessage("Failed to load Coordinator Chat: " + e.message);
    showChatLoadError("coordinator", "Failed to load Coordinator Chat: " + e.message);
  }
  if (!isCurrent()) return;
  // One shared conversation (chat parity 6/6): the full OpenCode session
  // transcript is the single surface, rendered through the same
  // incremental transcript renderer as card sessions — no duplicated
  // second transcript section below the chat. Board-action results are
  // rendered separately in the header; when no transcript is available yet
  // (no coordinator session), fall back to stored messages.
  let renderedTranscript = false;
  // Keep any live holder from streamed partials on screen while the
  // transcript fetch is in flight; the full render below (and the
  // stored-message fallback) supersede it synchronously in one frame, so
  // streamed messages never blank out during the reload.
  try {
    const transcript = await fetchJson(`/api/projects/${pid}/coordinator-chat/transcript`);
    if (!isCurrent()) return;
    const transcriptMessages = Array.isArray(transcript)
      ? transcript
      : asArray(transcript, ["messages", "data"]);
    // Re-apply events that arrived while this fetch was in flight on
    // top of the (possibly stale) snapshot instead of erasing them.
    const arrivals = mergeChatLiveArrivals(
      transcriptMessages,
      coordinatorTranscriptMessages,
      streamWatermark,
      coordinatorStreamState
    );
    coordinatorTranscriptMessages = transcriptMessages;
    coordinatorChatNextCursor = chatPageNextCursor(transcript);
    coordinatorStreamState = chatStreamStateForSession(
      coordinatorStreamState,
      chatSessionId
    );
    coordinatorUpstreamSessionId = chatSessionId;
    if (transcriptMessages.length > 0) {
      renderSessionTranscript(transcriptMessages, listEl, {
        session_id: chatSessionId,
      });
      renderedTranscript = true;
    }
    // A full fetch reconciles the reducer only up to what the snapshot
    // actually reflects (the load-start watermark when live events
    // arrived during the fetch); see resyncChatStreamAfterLoad.
    coordinatorStreamState = resyncChatStreamAfterLoad(
      coordinatorStreamState,
      streamWatermark,
      arrivals
    );
  } catch (e) {
    if (!isCurrent()) return;
    renderedTranscript = false;
    loadFailed = true;
    showChatLoadError("coordinator", "Failed to load Coordinator Chat: " + e.message);
  }
  if (!isCurrent()) return;
  if (!renderedTranscript) {
    const nodes = storedMessages.map((message) => {
      const el = renderCoordinatorChatMessage(message);
      el.dataset.chatKey =
        "c:" + (message.id || chatSigOf([message.role, message.created_at, message.body]));
      el.dataset.chatSig = chatSigOf(message);
      return el;
    });
    if (nodes.length === 0) {
      const empty = document.createElement("p");
      empty.textContent = "No messages yet.";
      empty.dataset.chatKey = "__empty__";
      empty.dataset.chatSig = "empty";
      patchChatMessageList(listEl, [empty], {
        jumpButtonId: "coordinator-chat-jump-latest",
      });
    } else {
      // A chat_partial during the transcript await above can recreate
      // the live holder (and the optimistic bubble may already be
      // represented by a stored user node): the fallback history
      // render supersedes both, exactly like the transcript render.
      clearCoordinatorChatLiveHolders(listEl);
      dropCoordinatorChatOptimisticIfRepresented(
        listEl,
        storedMessages
          .filter((message) => String((message && (message.role || message.type)) || "").toLowerCase() === "user")
          .map((message) => message.body || message.text || "")
      );
      patchChatMessageList(listEl, nodes, {
        jumpButtonId: "coordinator-chat-jump-latest",
        enterClass: "chat-enter",
      });
      positionCoordinatorOptimisticBubble(listEl);
    }
  }
  // Stored actions are shown in the header for both the transcript and
  // stored-message fallback paths, never appended to a chat message.
  appendCoordinatorActionChips(listEl, storedMessages);
  if (!isCurrent()) return;
  // Server-backed pending/inbox state: a reload mid-turn restores the
  // pending bubble, running status, Stop button and queue mode from the
  // durable turn rows (plus the persisted local outbox and upstream inbox)
  // instead of looking idle.
  const userTexts = storedMessages
    .filter(
      (message) =>
        String((message && (message.role || message.type)) || "").toLowerCase() === "user"
    )
    .map((message) => message.body || message.text || "");
  restoreCoordinatorChatTurnState(storedTurns, userTexts);
  renderCoordinatorChatTurns(listEl, pid, storedTurns);
  restoreCoordinatorChatQueue();
  // Active session is known now: re-render so only this target's chips show.
  renderCoordinatorChatQueue();
  refreshCoordinatorChatInbox(pid).catch(() => {});
  await loadCoordinatorChatSettings(pid, generation, providersModelsPromise);
  if (!isCurrent()) return;
  if (!loadFailed) clearChatFailedSend("coordinator");
  restoreCoordinatorDraft();
  refreshActiveTabInsightsIfSessionChanged(chatTabsActive(chatTabsState));
}

function appendCoordinatorActionChips(listEl, storedMessages) {
  // Board-action results are transient header chrome, never transcript rows.
  // Prefer the shell containing the transcript so this also works for a
  // mounted shell clone; fall back to the live coordinator header.
  const shell = listEl && listEl.closest ? listEl.closest(".chat-shell") : null;
  const container =
    (shell && shell.querySelector(".coordinator-chat-action-results")) ||
    (typeof $ === "function" ? $("coordinator-chat-action-results") : null) ||
    (typeof document !== "undefined"
      ? document.querySelector(".coordinator-chat-header .coordinator-chat-action-results")
      : null);
  if (!container) return;
  if (container._coordinatorActionFadeTimer) {
    clearTimeout(container._coordinatorActionFadeTimer);
    container._coordinatorActionFadeTimer = null;
  }
  container.classList.remove("is-fading");
  container.innerHTML = "";
  const actions = [];
  for (const message of storedMessages || []) {
    if (message && Array.isArray(message.actions)) actions.push(...message.actions);
  }
  for (const action of actions) {
    const chip = document.createElement("span");
    chip.className =
      "badge coordinator-chat-action-chip coordinator-chat-action-" + (action.status || "");
    chip.textContent = (action.op || "unknown") + ": " + (action.status || "");
    if (action.error) {
      chip.title = action.error;
      chip.setAttribute("aria-label", chip.textContent + " — " + action.error);
    }
    container.appendChild(chip);
  }
  if (!actions.length) return;
  container._coordinatorActionFadeTimer = setTimeout(() => {
    container.classList.add("is-fading");
    container._coordinatorActionFadeTimer = null;
  }, 20000);
}

function populateChatProviderSelect(selected) {
  const select = $("chat-provider-select");
  if (!select) return;
  const previous = selected !== undefined ? (selected || "") : (select.value || "");
  select.innerHTML = "";
  const placeholder = document.createElement("option");
  placeholder.value = "";
  placeholder.textContent = allProviders.length ? "Select provider…" : "(default model)";
  select.appendChild(placeholder);
  const seen = new Set([""]);
  for (const provider of allProviders) {
    const value = provider.id || provider.providerID || provider.providerId || provider.name || "";
    if (!value || seen.has(value)) continue;
    seen.add(value);
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = provider.name || value;
    select.appendChild(opt);
  }
  if (previous && !seen.has(previous)) {
    const opt = document.createElement("option");
    opt.value = previous;
    opt.textContent = previous;
    select.appendChild(opt);
  }
  select.value = previous;
}

function populateChatModelSelect(providerId, selected) {
  const select = $("chat-model-select");
  if (!select) return;
  const previous = selected !== undefined ? (selected || "") : (select.value || "");
  select.innerHTML = "";
  const placeholder = document.createElement("option");
  placeholder.value = "";
  placeholder.textContent = allModels.length ? "Select model…" : "(default model)";
  select.appendChild(placeholder);
  const seen = new Set([""]);
  const filtered = allModels.filter((model) => {
    const owner = model.providerID || model.providerId || model.provider_id;
    if (!providerId || !owner) return true;
    return owner === providerId;
  });
  for (const model of filtered) {
    const value = model.modelID || model.modelId || model.model_id || model.id || "";
    if (!value || seen.has(value)) continue;
    seen.add(value);
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = model.name || value;
    select.appendChild(opt);
  }
  if (previous && !seen.has(previous)) {
    const opt = document.createElement("option");
    opt.value = previous;
    opt.textContent = previous;
    select.appendChild(opt);
  }
  select.value = previous;
}

function populateChatAgentSelect(selected) {
  const select = $("chat-agent-select");
  if (!select) return;
  const previous = selected !== undefined ? (selected || "") : (select.value || "");
  select.innerHTML = "";
  const seen = new Set();
  const addOption = (value, label, meta) => {
    const v = String(value || "").trim();
    if (!v || seen.has(v)) return;
    seen.add(v);
    const opt = document.createElement("option");
    opt.value = v;
    opt.textContent = label || v;
    const info = meta && typeof meta === "object" ? meta : {};
    const rawMode = info.mode == null ? "" : String(info.mode).trim();
    if (rawMode) {
      opt.dataset.mode = rawMode;
      try { opt.setAttribute("data-mode", rawMode); } catch (e) { /* ignore */ }
    }
    const rawEnabled = info.enabled;
    const disabledByMeta =
      rawEnabled === false ||
      (typeof rawEnabled === "string" &&
        rawEnabled.trim().toLowerCase() === "false");
    const isSubagent = rawMode.toLowerCase() === "subagent";
    if (disabledByMeta || isSubagent) {
      opt.disabled = true;
      opt.dataset.enabled = "false";
      try { opt.setAttribute("data-enabled", "false"); } catch (e) { /* ignore */ }
    } else if (
      rawEnabled === true ||
      (typeof rawEnabled === "string" &&
        rawEnabled.trim().toLowerCase() === "true")
    ) {
      opt.dataset.enabled = "true";
      try { opt.setAttribute("data-enabled", "true"); } catch (e) { /* ignore */ }
    }
    select.appendChild(opt);
  };
  const defaultOpt = document.createElement("option");
  defaultOpt.value = "";
  defaultOpt.textContent = "(default: build)";
  seen.add("");
  select.appendChild(defaultOpt);
  for (const builtin of coordinatorChatBuiltins || []) {
    addOption(
      builtin.slug || builtin.id || builtin.name,
      builtin.name || builtin.slug || builtin.id,
      builtin
    );
  }
  const profiles = (currentProjectId && agentsByProjectId[String(currentProjectId)]) || [];
  for (const agent of profiles) {
    addOption(agent.slug || agent.id, agent.slug || agent.id, agent);
  }
  for (const entry of coordinatorChatOpencodeAgents || []) {
    addOption(
      entry.slug || entry.id,
      entry.name || entry.slug || entry.id,
      entry
    );
  }
  if (previous && !seen.has(previous)) addOption(previous, previous, {});
  select.value = previous;
}

async function loadCoordinatorChatSettings(projectId, generation) {
  const providersModelsPromise = arguments.length > 2 ? arguments[2] : null;
  const pid = projectId || currentProjectId;
  if (!pid || !coordinatorChatIsCurrent(pid, generation)) return;
  try {
    const settings = await fetchJson(`/api/projects/${pid}/coordinator-chat/settings`);
    if (!coordinatorChatIsCurrent(pid, generation)) return;
    if (providersModelsPromise) {
      await providersModelsPromise;
    } else {
      await loadProvidersAndModels(pid);
    }
    if (!coordinatorChatIsCurrent(pid, generation)) return;
    // The full app routes saved settings through per-tab composer state so
    // the composer status line stays in sync; isolated test harnesses may
    // extract only this function and get the direct population fallback.
    if (typeof applyCoordinatorChatComposerSettings === "function") {
      applyCoordinatorChatComposerSettings(settings || {});
    } else {
      populateChatProviderSelect(settings.provider_id || "");
      populateChatModelSelect(settings.provider_id || "", settings.model_id || "");
      populateChatAgentSelect(settings.agent_slug || "");
      const variantEl = $("chat-variant-input");
      if (variantEl) variantEl.value = settings.variant || "";
    }
  } catch (e) {
    if (!coordinatorChatIsCurrent(pid, generation)) return;
    setMessage("Failed to load Coordinator Chat model settings: " + e.message);
  }
}

async function loadOpencodeHealth() {
  const dot = $("health-dot");
  const text = $("health-text");
  try {
    const res = await fetch("/api/opencode/health");
    if (res.ok) {
      dot.className = "health-dot ok";
      text.textContent = "opencode: connected";
    } else {
      dot.className = "health-dot bad";
      text.textContent = "opencode: unavailable (" + res.status + ")";
    }
  } catch (e) {
    dot.className = "health-dot bad";
    text.textContent = "opencode: unavailable";
  }
}

async function loadDefaultModel() {
  const el = $("default-model");
  if (!el) return;
  try {
    const data = await fetchJson("/api/opencode/default-model");
    const provider = (data && (data.providerID || data.providerId || data.provider_id)) || "";
    const model = (data && (data.modelID || data.modelId || data.model_id || data.id)) || "";
    el.textContent =
      "Default model: " +
      (provider && model ? provider + "/" + model : model || provider || "unknown");
  } catch (e) {
    el.textContent = "Default model: unavailable (" + e.message + ")";
  }
}

// BEGIN board-sort-pure
// Pure, DOM-free board card sorting helpers. Kept self-contained (only
// touching localStorage through the helpers below) so tests/board_sorting.rs
// can extract and exercise them under node/gjs without a browser.
var BOARD_SORT_STORAGE_KEY = "opencode-board-board-sort";
var BOARD_SORT_FIELDS = [
  "priority",
  "title",
  "ticket_key",
  "created_at",
  "updated_at",
  "agent",
  "model",
  "position"
];

function normalizeBoardSortSelection(field, direction) {
  var rawField = field === null || field === undefined ? "" : String(field).trim().toLowerCase();
  if (rawField === "manual") rawField = "";
  if (rawField === "created") rawField = "created_at";
  if (rawField === "updated") rawField = "updated_at";
  if (BOARD_SORT_FIELDS.indexOf(rawField) === -1) {
    return { field: "", direction: "" };
  }
  var defaultDirection = rawField === "priority" ? "desc" : "asc";
  var rawDirection = direction === null || direction === undefined ? "" : String(direction).trim().toLowerCase();
  var normalizedDirection =
    rawDirection === "asc" || rawDirection === "desc" ? rawDirection : defaultDirection;
  return { field: rawField, direction: normalizedDirection };
}

function boardSortPreferenceKey(userId, scopeId) {
  var userPart = userId === null || userId === undefined ? "" : String(userId);
  var scopePart = scopeId === null || scopeId === undefined ? "" : String(scopeId);
  return "user:" + userPart + "|scope:" + scopePart;
}

function boardSortStorage() {
  try {
    if (typeof localStorage !== "undefined" && localStorage) return localStorage;
    if (typeof globalThis !== "undefined" && globalThis.localStorage) return globalThis.localStorage;
  } catch (e) {
    // Storage can be unavailable (private mode, disabled origin): sort in memory.
  }
  return null;
}

function readBoardSortMap() {
  var storage = boardSortStorage();
  if (!storage) return {};
  try {
    var raw = storage.getItem(BOARD_SORT_STORAGE_KEY);
    if (!raw) return {};
    var parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    return parsed;
  } catch (e) {
    return {};
  }
}

function writeBoardSortMap(map) {
  var storage = boardSortStorage();
  if (!storage) return;
  try {
    if (!map || typeof map !== "object" || Object.keys(map).length === 0) {
      storage.removeItem(BOARD_SORT_STORAGE_KEY);
      return;
    }
    storage.setItem(BOARD_SORT_STORAGE_KEY, JSON.stringify(map));
  } catch (e) {}
}

function loadBoardSortPreference(userId, scopeId) {
  var map = readBoardSortMap();
  var key = boardSortPreferenceKey(userId, scopeId);
  var entry = map && Object.prototype.hasOwnProperty.call(map, key) ? map[key] : null;
  if (!entry || typeof entry !== "object") return { field: "", direction: "" };
  return normalizeBoardSortSelection(entry.field, entry.direction);
}

function saveBoardSortPreference(userId, scopeId, field, direction) {
  var selection = normalizeBoardSortSelection(field, direction);
  var map = readBoardSortMap();
  var key = boardSortPreferenceKey(userId, scopeId);
  if (!selection.field) {
    if (map && Object.prototype.hasOwnProperty.call(map, key)) {
      delete map[key];
      writeBoardSortMap(map);
    }
    return selection;
  }
  map[key] = { field: selection.field, direction: selection.direction };
  writeBoardSortMap(map);
  return selection;
}

function clearBoardSortPreference(userId, scopeId) {
  var map = readBoardSortMap();
  var key = boardSortPreferenceKey(userId, scopeId);
  if (map && Object.prototype.hasOwnProperty.call(map, key)) {
    delete map[key];
    writeBoardSortMap(map);
  }
}

function boardSortIsMissing(value) {
  if (value === null || value === undefined) return true;
  if (typeof value === "string") return value.trim() === "";
  return false;
}

function boardSortFirstString(card, fields) {
  if (!card) return "";
  for (var i = 0; i < fields.length; i++) {
    var value = card[fields[i]];
    if (!boardSortIsMissing(value)) return String(value).trim();
  }
  return "";
}

function boardSortPriorityRank(card) {
  var raw =
    card && card.priority !== null && card.priority !== undefined
      ? String(card.priority).trim().toLowerCase()
      : "";
  if (raw === "urgent") return 4;
  if (raw === "high") return 3;
  if (raw === "medium") return 2;
  if (raw === "low") return 1;
  return null;
}

function boardSortTimestampValue(card, field) {
  if (!card) return null;
  var raw = card[field];
  if (boardSortIsMissing(raw)) return null;
  if (typeof raw === "number" && isFinite(raw)) return raw;
  var str = String(raw).trim();
  var ms = Date.parse(str);
  if (!isNaN(ms)) return ms;
  return null;
}

function boardSortPositionValue(card) {
  if (!card) return null;
  var raw = card.position;
  if (raw === null || raw === undefined) return null;
  if (typeof raw === "string" && raw.trim() === "") return null;
  var num = typeof raw === "number" ? raw : Number(raw);
  if (!isFinite(num)) return null;
  return num;
}

function compareNaturalStrings(a, b) {
  var left = String(a).split(/(\d+)/);
  var right = String(b).split(/(\d+)/);
  var len = Math.max(left.length, right.length);
  for (var i = 0; i < len; i++) {
    var l = i < left.length ? left[i] : "";
    var r = i < right.length ? right[i] : "";
    if (l === r) continue;
    var lNum = /^\d+$/.test(l);
    var rNum = /^\d+$/.test(r);
    if (lNum && rNum) {
      var ln = Number(l);
      var rn = Number(r);
      if (ln !== rn) return ln < rn ? -1 : 1;
      if (l.length !== r.length) return l.length < r.length ? -1 : 1;
    } else {
      var lLower = l.toLowerCase();
      var rLower = r.toLowerCase();
      if (lLower !== rLower) return lLower < rLower ? -1 : 1;
    }
  }
  return 0;
}

function compareBoardSortText(a, b) {
  var left = String(a).toLowerCase();
  var right = String(b).toLowerCase();
  if (left === right) return 0;
  return left < right ? -1 : 1;
}

function compareBoardSortNumbers(a, b) {
  if (a === b) return 0;
  return a < b ? -1 : 1;
}

function compareBoardSortValues(aValue, bValue, desc, compareFn) {
  var aMissing = boardSortIsMissing(aValue);
  var bMissing = boardSortIsMissing(bValue);
  if (aMissing && bMissing) return 0;
  if (aMissing) return 1;
  if (bMissing) return -1;
  var cmp = compareFn(aValue, bValue);
  if (cmp === 0) return 0;
  return desc ? -cmp : cmp;
}

function compareBoardCardsNormalized(a, b, field, direction) {
  var desc = direction === "desc";
  if (field === "priority") {
    return compareBoardSortValues(
      boardSortPriorityRank(a),
      boardSortPriorityRank(b),
      desc,
      compareBoardSortNumbers
    );
  }
  if (field === "title") {
    return compareBoardSortValues(
      boardSortFirstString(a, ["title"]),
      boardSortFirstString(b, ["title"]),
      desc,
      compareBoardSortText
    );
  }
  if (field === "ticket_key") {
    return compareBoardSortValues(
      boardSortFirstString(a, ["ticket_key"]),
      boardSortFirstString(b, ["ticket_key"]),
      desc,
      compareNaturalStrings
    );
  }
  if (field === "created_at") {
    return compareBoardSortValues(
      boardSortTimestampValue(a, "created_at"),
      boardSortTimestampValue(b, "created_at"),
      desc,
      compareBoardSortNumbers
    );
  }
  if (field === "updated_at") {
    return compareBoardSortValues(
      boardSortTimestampValue(a, "updated_at"),
      boardSortTimestampValue(b, "updated_at"),
      desc,
      compareBoardSortNumbers
    );
  }
  if (field === "agent") {
    return compareBoardSortValues(
      boardSortFirstString(a, ["agent_slug", "agent_id", "pinned_agent_id"]),
      boardSortFirstString(b, ["agent_slug", "agent_id", "pinned_agent_id"]),
      desc,
      compareBoardSortText
    );
  }
  if (field === "model") {
    return compareBoardSortValues(
      boardSortFirstString(a, ["model_id", "pinned_model_id"]),
      boardSortFirstString(b, ["model_id", "pinned_model_id"]),
      desc,
      compareBoardSortText
    );
  }
  if (field === "position") {
    return compareBoardSortValues(
      boardSortPositionValue(a),
      boardSortPositionValue(b),
      desc,
      compareBoardSortNumbers
    );
  }
  return 0;
}

function compareBoardCards(a, b, field, direction) {
  var selection = normalizeBoardSortSelection(field, direction);
  if (!selection.field) return 0;
  return compareBoardCardsNormalized(a, b, selection.field, selection.direction);
}

function sortBoardCards(cards, field, direction) {
  var list = Array.isArray(cards) ? cards : [];
  var selection = normalizeBoardSortSelection(field, direction);
  if (!selection.field) return list.slice();
  var decorated = list.map(function (card, index) {
    return { card: card, index: index };
  });
  decorated.sort(function (left, right) {
    var cmp = compareBoardCardsNormalized(
      left.card,
      right.card,
      selection.field,
      selection.direction
    );
    if (cmp !== 0) return cmp;
    return left.index - right.index;
  });
  return decorated.map(function (entry) {
    return entry.card;
  });
}
// END board-sort-pure

// ---------------------------------------------------------------- board filters (client-side)
// Text search (title/description/labels), label filter chips and the
// assigned-agent filter operate on the already-loaded board. The unfiltered
// board stays in `currentBoard`; renderBoard() shows only matching cards.

function hasActiveBoardFilters() {
  return !!(
    (boardFilterText && boardFilterText.trim()) ||
    (boardFilterLabels && boardFilterLabels.size > 0) ||
    (boardFilterAgentId && String(boardFilterAgentId).trim())
  );
}

function isBoardFilterActive() {
  return hasActiveBoardFilters();
}

function activeBoardFilters() {
  return {
    text: boardFilterText || "",
    labels: Array.from(boardFilterLabels || []),
    agentId: boardFilterAgentId || "",
  };
}

function describeActiveBoardFilters() {
  const parts = [];
  if (boardFilterText && boardFilterText.trim()) parts.push("search: " + boardFilterText.trim());
  if (boardFilterLabels && boardFilterLabels.size > 0) {
    parts.push("labels: " + Array.from(boardFilterLabels).join(", "));
  }
  if (boardFilterAgentId) {
    parts.push(
      "agent: " +
        (String(boardFilterAgentId) === UNASSIGNED_AGENT_FILTER
          ? "unassigned"
          : boardFilterAgentId)
    );
  }
  return parts.join("; ");
}

function cardLabelsList(card) {
  if (!card) return [];
  return parseCommaList(labelsToText(card.labels));
}

function cardMatchesFilters(card) {
  if (!card || !hasActiveBoardFilters()) return true;
  // Text search over title, description and labels (every term must match).
  const text = (boardFilterText || "").trim().toLowerCase();
  if (text) {
    const haystack = [
      card.title || "",
      card.description || "",
      cardLabelsList(card).join(" "),
    ]
      .join(" ")
      .toLowerCase();
    for (const term of text.split(/\s+/).filter(Boolean)) {
      if (!haystack.includes(term)) return false;
    }
  }
  // Label filter chips: every selected label must be on the card.
  if (boardFilterLabels && boardFilterLabels.size > 0) {
    const cardLabels = cardLabelsList(card).map((label) => label.toLowerCase());
    for (const wanted of boardFilterLabels) {
      if (!cardLabels.includes(String(wanted).toLowerCase())) return false;
    }
  }
  // Assigned-agent filter: assigned agent, else pinned agent; the
  // __unassigned__ sentinel matches cards with no agent at all.
  if (boardFilterAgentId) {
    const wanted = String(boardFilterAgentId);
    if (wanted === UNASSIGNED_AGENT_FILTER) {
      if (card.agent_id || card.pinned_agent_id || card.agent_slug) return false;
    } else {
      const slug = card.agent_slug ? String(card.agent_slug) : "";
      const matches =
        String(card.agent_id || "") === wanted ||
        String(card.pinned_agent_id || "") === wanted ||
        slug === wanted ||
        slug.toLowerCase() === wanted.toLowerCase();
      if (!matches) return false;
    }
  }
  return true;
}

function matchesBoardFilters(card) {
  return cardMatchesFilters(card);
}

function filterBoardCards(cards) {
  return (Array.isArray(cards) ? cards : []).filter((card) => cardMatchesFilters(card));
}

function applyBoardFilters(board) {
  const lists = boardLists(board);
  return {
    ...board,
    lists: lists.map((list) => ({
      ...list,
      cards: filterBoardCards(Array.isArray(list.cards) ? list.cards : asArray(list, ["cards"])),
    })),
  };
}

function setBoardFilterText(value) {
  boardFilterText = value || "";
  filterText = boardFilterText;
}

function allCardsOnBoard(board) {
  const cards = [];
  for (const list of boardLists(board || currentBoard)) {
    const listCards = Array.isArray(list.cards) ? list.cards : asArray(list, ["cards"]);
    for (const card of listCards) cards.push(card);
  }
  return cards;
}

function findCardOnBoard(cardId) {
  if (!cardId) return null;
  return allCardsOnBoard(currentBoard).find((card) => String(card.id) === String(cardId)) || null;
}

function findCardById(cardId) {
  return findCardOnBoard(cardId);
}

// BEGIN board-optimistic-move-pure
// Optimistic drag/drop rendering: apply a card move to the current board
// snapshot immediately so the card visibly changes column before the PATCH
// round trip finishes. Pure data helpers (no DOM), extracted by
// tests/board_optimistic_move_pure.rs. `boardOptimisticMoveCard` mutates the
// snapshot in place and returns a token that `boardOptimisticMoveRestore`
// uses to undo it when the PATCH fails; the next loadBoard replaces the whole
// snapshot anyway.
function boardOptimisticLists(board) {
  if (!board) return [];
  if (Array.isArray(board.lists)) return board.lists;
  if (board.data && Array.isArray(board.data.lists)) return board.data.lists;
  return [];
}

function boardOptimisticMoveCard(board, cardId, targetListId) {
  if (!board || !cardId || !targetListId) return null;
  var lists = boardOptimisticLists(board);
  var target = lists.find(function (list) {
    return String(list.id) === String(targetListId);
  });
  if (!target) return null;
  var card = null;
  var source = null;
  var sourceIndex = -1;
  for (var i = 0; i < lists.length; i += 1) {
    var cards = Array.isArray(lists[i].cards) ? lists[i].cards : [];
    for (var j = 0; j < cards.length; j += 1) {
      if (String(cards[j].id) === String(cardId)) {
        source = lists[i];
        sourceIndex = j;
        card = cards[j];
        break;
      }
    }
    if (card) break;
  }
  if (!card || !source) return null;
  var previous = {
    list_id: card.list_id,
    list_kind: card.list_kind,
    kind: card.kind,
    list_name: card.list_name,
    position: card.position
  };
  (Array.isArray(source.cards) ? source.cards : []).splice(sourceIndex, 1);
  if (!Array.isArray(target.cards)) target.cards = [];
  target.cards.push(card);
  card.list_id = target.id;
  card.list_kind = target.kind || "";
  card.kind = target.kind || card.kind;
  card.list_name = target.name || "";
  return {
    cardId: String(cardId),
    fromListId: source.id,
    fromIndex: sourceIndex,
    previous: previous
  };
}

function boardOptimisticMoveRestore(board, move) {
  if (!board || !move) return false;
  var lists = boardOptimisticLists(board);
  var from = lists.find(function (list) {
    return String(list.id) === String(move.fromListId);
  });
  if (!from) return false;
  var card = null;
  for (var i = 0; i < lists.length; i += 1) {
    var cards = Array.isArray(lists[i].cards) ? lists[i].cards : [];
    for (var j = 0; j < cards.length; j += 1) {
      if (String(cards[j].id) === String(move.cardId)) {
        card = cards[j];
        cards.splice(j, 1);
        break;
      }
    }
    if (card) break;
  }
  if (!card) return false;
  if (!Array.isArray(from.cards)) from.cards = [];
  from.cards.splice(Math.min(move.fromIndex, from.cards.length), 0, card);
  if (move.previous) {
    card.list_id = move.previous.list_id;
    card.list_kind = move.previous.list_kind;
    card.kind = move.previous.kind;
    card.list_name = move.previous.list_name;
    card.position = move.previous.position;
  }
  return true;
}
// END board-optimistic-move-pure

// Distinct labels present on the current board, sorted case-insensitively.
function availableBoardLabels(board) {
  const seen = new Map();
  for (const card of allCardsOnBoard(board || currentBoard)) {
    for (const label of cardLabelsList(card)) {
      const key = label.toLowerCase();
      if (!seen.has(key)) seen.set(key, label);
    }
  }
  return Array.from(seen.values()).sort((a, b) => a.localeCompare(b));
}

// Assigned/pinned agents present on the current board, plus any agents
// already fetched for known projects. Each option value is the agent id
// (falling back to the slug); labels are the slug.
function availableBoardAgents(board) {
  const byValue = new Map();
  function offer(value, slug) {
    const v = value ? String(value) : "";
    if (!v || byValue.has(v)) return;
    byValue.set(v, slug ? String(slug) : v);
  }
  for (const agents of Object.values(agentsByProjectId || {})) {
    for (const agent of agents || []) {
      offer(agent.id, agent.slug || agent.name || agent.id);
    }
  }
  for (const card of allCardsOnBoard(board || currentBoard)) {
    // The assigned agent is shown by slug when known; pinned counts too,
    // since a pinned card with no assigned agent yet is still that agent's.
    offer(card.agent_id, card.agent_slug || card.agent_id);
    offer(card.pinned_agent_id, card.agent_slug || card.pinned_agent_id);
    if (!card.agent_id && !card.pinned_agent_id && card.agent_slug) {
      offer(card.agent_slug, card.agent_slug);
    }
  }
  return Array.from(byValue.entries())
    .map(([value, label]) => ({ value, label }))
    .sort((a, b) => a.label.localeCompare(b.label));
}

function renderLabelFilterChips() {
  const container = $("board-label-filters");
  if (!container) return;
  container.innerHTML = "";
  const labels = availableBoardLabels(currentBoard);
  // Keep selected labels visible as chips even if no current card has them.
  for (const selected of boardFilterLabels || []) {
    if (!labels.some((label) => label.toLowerCase() === String(selected).toLowerCase())) {
      labels.push(String(selected));
    }
  }
  for (const label of labels) {
    const chip = document.createElement("button");
    chip.type = "button";
    chip.className = "label-chip filter-chip label-filter-chip";
    chip.dataset.label = label;
    chip.setAttribute("data-label", label);
    chip.textContent = label;
    const active = Array.from(boardFilterLabels || []).some(
      (selected) => String(selected).toLowerCase() === label.toLowerCase()
    );
    chip.classList.toggle("active", active);
    chip.classList.toggle("selected", active);
    chip.setAttribute("aria-pressed", active ? "true" : "false");
    chip.title = active ? "Clear label filter: " + label : "Filter by label: " + label;
    container.appendChild(chip);
  }
}

function refreshBoardFilterControls() {
  // Rebuild the agent <select> options from the current board/agents,
  // preserving the current selection (and the Unassigned sentinel).
  const select = $("board-agent-filter");
  if (select) {
    const previous = boardFilterAgentId || "";
    select.innerHTML = "";
    const allOpt = document.createElement("option");
    allOpt.value = "";
    allOpt.textContent = "All agents";
    select.appendChild(allOpt);
    const unassignedOpt = document.createElement("option");
    unassignedOpt.value = UNASSIGNED_AGENT_FILTER;
    unassignedOpt.textContent = "Unassigned";
    select.appendChild(unassignedOpt);
    const seen = new Set(["", UNASSIGNED_AGENT_FILTER]);
    for (const agent of availableBoardAgents(currentBoard)) {
      if (seen.has(agent.value)) continue;
      seen.add(agent.value);
      const opt = document.createElement("option");
      opt.value = agent.value;
      opt.textContent = agent.label;
      select.appendChild(opt);
    }
    if (previous && !seen.has(previous)) {
      const opt = document.createElement("option");
      opt.value = previous;
      opt.textContent = previous;
      select.appendChild(opt);
    }
    select.value = previous;
  }
  renderLabelFilterChips();
}

function renderBoardFilters() {
  refreshBoardFilterControls();
}

// Board sorting wiring: the pure normalize/sort/persistence helpers live in
// the marked `board-sort-pure` block above; these functions connect them to
// the toolbar controls and render state.
function currentBoardSortUserId() {
  if (currentUser && currentUser.id) return String(currentUser.id);
  if (currentUser && currentUser.email) return String(currentUser.email);
  return "anonymous";
}

function currentBoardSortScopeId() {
  if (isAllProjectsView) return ALL_PROJECTS_VIEW_ID;
  if (currentProjectId) return String(currentProjectId);
  return "default";
}

function boardSortFieldLabel(field) {
  var labels = {
    priority: "priority",
    title: "title",
    ticket_key: "ticket key",
    created_at: "created",
    updated_at: "updated",
    agent: "agent",
    model: "model",
    position: "position"
  };
  return labels[field] || field || "manual";
}

// Mirror the active sort onto an element as data attributes (dataset is set
// through setAttribute so `data-sort-field`/`data-sort-direction` stay the
// single source of truth for tests and CSS).
function applyBoardSortAttributes(el, selection) {
  if (!el) return;
  el.setAttribute("data-sort-field", selection.field);
  el.setAttribute("data-sort-direction", selection.direction);
}

function loadBoardSortForCurrentScope() {
  var selection = loadBoardSortPreference(
    currentBoardSortUserId(),
    currentBoardSortScopeId()
  );
  boardSortField = selection.field;
  boardSortDirection = selection.direction;
  renderBoardSortControls();
  return selection;
}

function applyCardSort(cards, field, direction) {
  var selection = normalizeBoardSortSelection(field, direction);
  return sortBoardCards(cards, selection.field, selection.direction);
}

function renderBoardSortControls() {
  var selection = normalizeBoardSortSelection(boardSortField, boardSortDirection);
  var select = $("board-sort-field");
  if (select) {
    if (select.value !== selection.field) select.value = selection.field;
  }
  var directionBtn = $("board-sort-direction-btn");
  if (directionBtn) {
    var isDesc = selection.direction === "desc";
    if (selection.field) {
      directionBtn.textContent = isDesc ? "↓ Desc" : "↑ Asc";
      directionBtn.setAttribute(
        "aria-label",
        "Sort direction: " + (isDesc ? "descending" : "ascending")
      );
      directionBtn.title =
        "Toggle sort direction (currently " + (isDesc ? "descending" : "ascending") + ")";
    } else {
      directionBtn.textContent = "↕ Direction";
      directionBtn.setAttribute("aria-label", "Sort direction: manual order");
      directionBtn.title = "Choose a sort field first";
    }
    directionBtn.disabled = !selection.field;
    directionBtn.setAttribute("data-sort-direction", selection.direction);
  }
  var resetBtn = $("board-sort-reset-btn");
  if (resetBtn) {
    resetBtn.disabled = !selection.field;
    resetBtn.title = selection.field
      ? "Clear sort and return to manual order"
      : "Already using manual order";
  }
  var statusEl = $("board-sort-status");
  if (statusEl) {
    if (selection.field) {
      statusEl.textContent =
        "Sorted by " +
        boardSortFieldLabel(selection.field) +
        " (" +
        (selection.direction === "desc" ? "descending" : "ascending") +
        ")";
      statusEl.classList.add("active");
    } else {
      statusEl.textContent = "Manual order";
      statusEl.classList.remove("active");
    }
    applyBoardSortAttributes(statusEl, selection);
  }
}

function setBoardSort(field, direction) {
  var selection = normalizeBoardSortSelection(field, direction);
  boardSortField = selection.field;
  boardSortDirection = selection.direction;
  var userId = currentBoardSortUserId();
  var scopeId = currentBoardSortScopeId();
  if (selection.field) {
    saveBoardSortPreference(userId, scopeId, selection.field, selection.direction);
  } else {
    clearBoardSortPreference(userId, scopeId);
  }
  renderBoardSortControls();
  if (currentBoard) renderBoard(currentBoard);
  return selection;
}

function clearBoardSort() {
  boardSortField = "";
  boardSortDirection = "";
  clearBoardSortPreference(currentBoardSortUserId(), currentBoardSortScopeId());
  renderBoardSortControls();
  if (currentBoard) renderBoard(currentBoard);
  return true;
}

function updateBoardFiltersStatus(visibleCount, totalCount) {
  const el = $("board-filters-status");
  if (!el) return;
  if (typeof visibleCount !== "number") {
    const all = allCardsOnBoard(currentBoard);
    totalCount = all.length;
    visibleCount = all.filter((card) => cardMatchesFilters(card)).length;
  }
  if (hasActiveBoardFilters()) {
    el.textContent =
      "Showing " + visibleCount + " of " + totalCount + " cards — filters active (" +
      describeActiveBoardFilters() + ")";
  } else {
    el.textContent = totalCount ? totalCount + " cards" : "";
  }
}

function clearBoardFilters(options) {
  const opts = options || {};
  const hadFilters = hasActiveBoardFilters();
  const description = describeActiveBoardFilters();
  setBoardFilterText("");
  boardFilterLabels = new Set();
  boardFilterAgentId = "";
  const searchEl = $("board-search");
  if (searchEl) searchEl.value = "";
  const agentEl = $("board-agent-filter");
  if (agentEl) agentEl.value = "";
  renderLabelFilterChips();
  if (!opts.skipRender && currentBoard) {
    renderBoard(currentBoard);
  }
  if (hadFilters && opts.announce) {
    setMessage(
      "Filters cleared (" + description +
        ") so card ordering stays correct. Drag the card again to move it."
    );
  }
  return hadFilters;
}

function clearFilters(options) {
  return clearBoardFilters(options);
}

// Announce/clear filters before drag: a filtered board hides cards, so a
// drop position computed against it could corrupt ordering. Filters are
// cleared (and announced) before the dragged move is applied; the DOM
// re-render is deferred until drop/dragend (see the drag handlers) so the
// drag source element is not destroyed mid-drag.
function announceAndClearFiltersBeforeDrag() {
  if (!hasActiveBoardFilters()) return "";
  const description = describeActiveBoardFilters();
  clearBoardFilters({ skipRender: true });
  pendingFilterClearBeforeDrag = description;
  const message =
    "Board filters were active (" + description +
    "), so they were cleared before drag to keep card ordering correct.";
  setMessage(message);
  return message;
}

function clearFiltersBeforeDrag() {
  return announceAndClearFiltersBeforeDrag();
}

function applyPendingFilterClearBeforeDrag() {
  if (!pendingFilterClearBeforeDrag) return;
  pendingFilterClearBeforeDrag = null;
  if (currentBoard) renderBoard(currentBoard);
}

function cardMatchesBoardFilters(card) {
  return cardMatchesFilters(card);
}

function onBoardSearchInput(value) {
  setBoardFilterText(value);
  if (currentBoard) renderBoard(currentBoard);
}

function setAgentFilter(value) {
  boardFilterAgentId = value || "";
  if (currentBoard) renderBoard(currentBoard);
}

function toggleLabelFilter(label) {
  if (!label) return;
  const existing = Array.from(boardFilterLabels).find(
    (candidate) => String(candidate).toLowerCase() === String(label).toLowerCase()
  );
  if (existing) {
    boardFilterLabels.delete(existing);
  } else {
    boardFilterLabels.add(String(label));
  }
  renderLabelFilterChips();
  if (currentBoard) renderBoard(currentBoard);
}

function updateBoardFilters() {
  refreshBoardFilterControls();
  if (currentBoard) renderBoard(currentBoard);
}

// ---------------------------------------------------------------- All projects view
// Aggregates cards across projects into one board grouped by list kind.
// Cards already carry project_id; each card also shows its project badge
// (project_name from the aggregated payload, else the projects lookup).
// Dragging across projects is disabled in this view: cards are not
// draggable and drops are refused with an explanation (see renderCard and
// the column drop handler). Moving a card between projects would also be
// rejected by the API, which requires a list in the card's own project.

function canonicalKindName(kind) {
  const found = BOARD_LIST_KINDS.find((entry) => entry.kind === kind);
  if (found) return found.name;
  return String(kind || "").replace(/_/g, " ").replace(/^\w/, (c) => c.toUpperCase());
}

function kindOrderIndex(kind) {
  const index = BOARD_LIST_KINDS.findIndex((entry) => entry.kind === kind);
  return index === -1 ? BOARD_LIST_KINDS.length : index;
}

// Merge per-project board payloads (each `{lists:[{kind,name,cards}]}`) into
// a single board with one list per kind, cards keeping their project_id.
function mergeBoardsByKind(boards) {
  const byKind = new Map();
  function bucket(kind, name) {
    const key = kind || "backlog";
    if (!byKind.has(key)) {
      byKind.set(key, { id: "all-" + key, kind: key, name: name || canonicalKindName(key), cards: [] });
    }
    return byKind.get(key);
  }
  for (const entry of BOARD_LIST_KINDS) bucket(entry.kind, entry.name);
  for (const board of boards || []) {
    if (!board) continue;
    for (const list of boardLists(board)) {
      const target = bucket(list.kind, list.name);
      const listCards = Array.isArray(list.cards) ? list.cards : asArray(list, ["cards"]);
      for (const card of listCards) {
        target.cards.push({
          ...card,
          project_name:
            card.project_name || projectNameForId(card.project_id) || card.project_name || null,
          list_kind: card.list_kind || list.kind || target.kind,
        });
      }
    }
  }
  const lists = Array.from(byKind.values()).sort(
    (a, b) => kindOrderIndex(a.kind) - kindOrderIndex(b.kind)
  );
  return { project: null, all_projects: true, is_all_projects: true, view: "all-projects", lists };
}

function aggregateBoardsByKind(boards) {
  return mergeBoardsByKind(boards);
}

function groupCardsByKind(boards) {
  return mergeBoardsByKind(boards);
}

async function loadAllProjectsBoard() {
  const boardGeneration = ++allProjectsBoardGeneration;
  const selectionGeneration = projectSelectionGeneration;
  const isCurrent = () =>
    boardGeneration === allProjectsBoardGeneration &&
    selectionGeneration === projectSelectionGeneration &&
    isAllProjectsView;
  // Refresh the project lookup so per-card project badges resolve, sharing
  // any in-flight startup/sync project-list request. A forced refresh may
  // supersede this request; in that case keep the board load but do not apply
  // the older project payload.
  const projectsRequest = fetchProjects();
  const projectsGeneration = projectsLoadGeneration;
  try {
    const projects = await projectsRequest;
    if (!isCurrent()) return;
    if (projects && projectsGeneration === projectsLoadGeneration && projects.length) {
      allProjects = projects;
      projectNameById = {};
      projectDirectoryById = {};
      for (const project of projects) rememberProjectLookup(project);
    }
  } catch (e) {
    if (!isCurrent()) return;
    // Fall through: badges degrade to project_id.
  }
  if (!isCurrent()) return;

  let aggregated = null;
  try {
    // Preferred: the server-side aggregated board (GET /api/board). Its
    // cards already carry project_id and project_name.
    const data = await fetchJson("/api/board");
    if (!isCurrent()) return;
    if (data && Array.isArray(data.lists)) {
      aggregated = data;
      if (
        Array.isArray(data.projects) &&
        projectsGeneration === projectsLoadGeneration
      ) {
        for (const project of data.projects) rememberProjectLookup(project);
      }
    }
  } catch (e) {
    if (!isCurrent()) return;
    aggregated = null; // fall back to client-side aggregation below
  }
  if (!isCurrent()) return;

  if (aggregated) {
    // Re-group client-side too, so flattened per-project lists (if a server
    // returns those) still render as one column per kind.
    currentBoard = mergeBoardsByKind([aggregated]);
  } else {
    // Client-side fallback: fetch every project's board and merge by kind.
    const projects = allProjects && allProjects.length ? allProjects : [];
    const boards = await Promise.all(
      projects.map(async (project) => {
        try {
          return await fetchJson(`/api/projects/${project.id}/board`);
        } catch (e) {
          return null;
        }
      })
    );
    if (!isCurrent()) return;
    currentBoard = mergeBoardsByKind(boards.filter(Boolean));
  }
  if (!isCurrent()) return;
  allProjectsBoard = currentBoard;
  loadBoardSortForCurrentScope();
  renderBoard(currentBoard);
  refreshBoardFilterControls();
  renderNotifications();
  return currentBoard;
}

async function selectAllProjects() {
  projectSelectionGeneration += 1;
  // Stash + clear the current project's composer/transcript and
  // invalidate its in-flight chat loads BEFORE entering the
  // All-projects view (coordinator chat is per-project there).
  beginCoordinatorChatProjectSwitch();
  isAllProjectsView = true;
  boardViewMode = "all-projects";
  $("board-title").textContent = "All projects";
  const notice = $("all-projects-notice");
  if (notice) notice.hidden = false;
  const allBtn = $("all-projects-btn");
  if (allBtn) allBtn.classList.add("active");
  for (const btn of $("projects-list").querySelectorAll("button")) {
    btn.classList.remove("active");
  }
  closeDrawer();
  const agentsPanel = $("agents-panel");
  if (agentsPanel) agentsPanel.hidden = true;
  closeProjectSettingsModal();
  await loadAllProjectsBoard();
}

function showAllProjectsView() {
  return selectAllProjects();
}

function enterAllProjectsView() {
  return selectAllProjects();
}

function isAllProjectsBoard() {
  return isAllProjectsView;
}

async function loadAllProjects() {
  return loadAllProjectsBoard();
}

// Would dropping `card` on a list belonging to `targetProjectId` move it
// across projects? Used to guard drops in the All-projects view (and,
// defensively, in a single-project board).
function wouldMoveAcrossProjects(card, targetProjectId) {
  if (!card || !targetProjectId) return false;
  return String(card.project_id || "") !== String(targetProjectId);
}

function confirmCrossProjectMove(card, targetProjectId) {
  const from = projectNameForCard(card) || card.project_id || "its project";
  const to = projectNameForId(targetProjectId) || targetProjectId;
  return confirm(
    "Move \"" + (card.title || "this card") + "\" from " + from + " to " + to +
      "? Dragging across projects is disabled in the All projects view."
  );
}

// ---------------------------------------------------------------- board

async function fetchAndRenderBoard(pid, generation, selectionGeneration = projectSelectionGeneration) {
  let boardData;
  try {
    boardData = await fetchJson(`/api/projects/${pid}/board`);
  } catch (e) {
    if (
      generation === boardLoadGeneration &&
      selectionGeneration === projectSelectionGeneration &&
      !isAllProjectsView &&
      String(currentProjectId || "") === String(pid)
    ) {
      setMessage("Failed to load board: " + e.message);
    }
    return;
  }
  // A mutation or project switch happened while this snapshot was in flight:
  // rendering it would overwrite the newer view, so drop it. The reload that
  // follows the mutation/selection fetches a fresh snapshot instead.
  if (
    generation !== boardLoadGeneration ||
    selectionGeneration !== projectSelectionGeneration ||
    isAllProjectsView ||
    String(currentProjectId || "") !== String(pid)
  ) return;
  currentBoard = boardData;
  renderBoard(boardData);
  refreshBoardFilterControls();
}

async function loadBoard(projectId) {
  // In the All-projects view every reload (WS events, drawer saves, quick
  // adds, ticks) must refresh the aggregated board, not one project.
  if (isAllProjectsView || projectId === ALL_PROJECTS_ID || projectId === "all") {
    return loadAllProjectsBoard();
  }
  const pid = projectId || currentProjectId;
  if (!pid) return;
  loadBoardSortForCurrentScope();
  const generation = boardLoadGeneration;
  const selectionGeneration = projectSelectionGeneration;
  const existing = boardLoadsInFlight.get(pid);
  if (
    existing &&
    existing.generation === generation &&
    existing.selectionGeneration === selectionGeneration
  ) {
    // Coalesce duplicate reloads (WS board_changed plus the post-PATCH
    // refresh, …): queue exactly one trailing fetch so every caller still
    // gets a snapshot at least as new as its request.
    existing.rerun = true;
    return existing.promise;
  }
  const entry = { generation, selectionGeneration, rerun: false, promise: null };
  entry.promise = (async () => {
    do {
      entry.rerun = false;
      await fetchAndRenderBoard(pid, generation, selectionGeneration);
    } while (
      entry.rerun &&
      generation === boardLoadGeneration &&
      selectionGeneration === projectSelectionGeneration
    );
  })();
  boardLoadsInFlight.set(pid, entry);
  try {
    const result = await entry.promise;
    if (
      selectionGeneration === projectSelectionGeneration &&
      !isAllProjectsView &&
      String(currentProjectId || "") === String(pid)
    ) {
      renderNotifications();
    }
    return result;
  } finally {
    if (boardLoadsInFlight.get(pid) === entry) boardLoadsInFlight.delete(pid);
  }
}

function boardLists(data) {
  if (data && Array.isArray(data.lists)) return data.lists;
  if (data && data.data && Array.isArray(data.data.lists)) return data.data.lists;
  return asArray(data, ["lists"]);
}

// Collapsed columns are a per-browser display preference (narrow rails),
// persisted in localStorage by list id; the column itself just carries the
// `column-collapsed` class. Rename/reorder are server-side (see
// PATCH /api/lists/{id}); collapse is intentionally not shared.
const COLLAPSED_COLUMNS_KEY = "opencode-board-collapsed-columns";

function collapsedColumnIds() {
  try {
    const raw = localStorage.getItem(COLLAPSED_COLUMNS_KEY);
    const parsed = raw ? JSON.parse(raw) : [];
    if (Array.isArray(parsed)) return new Set(parsed.map(String));
  } catch (e) {
    // Storage unavailable / corrupt: fall through to "nothing collapsed".
  }
  return new Set();
}

function isColumnCollapsed(listId) {
  return collapsedColumnIds().has(String(listId));
}

function setColumnCollapsed(listId, collapsed) {
  const ids = collapsedColumnIds();
  if (collapsed) ids.add(String(listId));
  else ids.delete(String(listId));
  try {
    localStorage.setItem(COLLAPSED_COLUMNS_KEY, JSON.stringify([...ids]));
  } catch (e) {
    // Best-effort persistence; the in-memory class toggle still applies.
  }
}

// BEGIN board-column-header-pure
function normalizeColumnHeaderLabel(value) {
  return String(value == null ? "" : value)
    .toLowerCase()
    .replace(/[\s_-]+/g, " ")
    .trim();
}

function columnHeaderLabels(list) {
  const name = list ? String(list.name == null ? "" : list.name).trim() : "";
  const rawKind = list ? String(list.kind == null ? "" : list.kind).trim() : "";
  const title = name || rawKind || "List";
  const kindBadge =
    rawKind && normalizeColumnHeaderLabel(rawKind) !== normalizeColumnHeaderLabel(title)
      ? rawKind
      : "";
  return { title, kindBadge };
}
// END board-column-header-pure

function renderBoard(data) {
  const columnsEl = $("board-columns");
  columnsEl.innerHTML = "";
  const lists = boardLists(data);
  const filtersActive = hasActiveBoardFilters();
  const sortSelection = normalizeBoardSortSelection(boardSortField, boardSortDirection);
  applyBoardSortAttributes($("board"), sortSelection);
  applyBoardSortAttributes(columnsEl, sortSelection);
  let totalCount = 0;
  let visibleCount = 0;
  for (const [listIndex, list] of lists.entries()) {
    const column = document.createElement("section");
    column.className = "column";
    column.dataset.listId = list.id;
    column.dataset.kind = list.kind || "";
    column.setAttribute("data-list-id", list.id);
    column.setAttribute("data-kind", list.kind || "");
    applyBoardSortAttributes(column, sortSelection);
    const columnProjectId = list.project_id || (isAllProjectsView ? "" : currentProjectId || "");
    if (columnProjectId) {
      column.dataset.projectId = columnProjectId;
      column.setAttribute("data-project-id", columnProjectId);
    }
    const collapsed = isColumnCollapsed(list.id);
    if (collapsed) column.classList.add("column-collapsed");
    column.dataset.collapsed = String(collapsed);
    column.setAttribute("data-collapsed", String(collapsed));

    const allCards = Array.isArray(list.cards) ? list.cards : asArray(list, ["cards"]);
    totalCount += allCards.length;
    // Client-side filtering and display sorting: only matching cards are
    // rendered and sorting works on a copy, so the underlying board data
    // (and its stored ordering) is left untouched.
    const visibleCards = filtersActive ? filterBoardCards(allCards) : allCards;
    const cards = sortSelection.field
      ? applyCardSort(visibleCards, sortSelection.field, sortSelection.direction)
      : visibleCards;
    visibleCount += cards.length;

    const heading = document.createElement("h3");
    const headerLabels = columnHeaderLabels(list);
    const nameSpan = document.createElement("span");
    nameSpan.className = "column-name";
    nameSpan.textContent = headerLabels.title;
    const countBadge = document.createElement("span");
    countBadge.className = "badge column-count";
    countBadge.textContent = String(allCards.length);
    countBadge.title = allCards.length + (allCards.length === 1 ? " card" : " cards");
    const sortIndicator = document.createElement("span");
    sortIndicator.className = "column-sort-indicator";
    applyBoardSortAttributes(sortIndicator, sortSelection);
    if (sortSelection.field) {
      sortIndicator.classList.add("active");
      sortIndicator.textContent = sortSelection.direction === "desc" ? "↓" : "↑";
      sortIndicator.title =
        "Sorted by " +
        boardSortFieldLabel(sortSelection.field) +
        " (" +
        (sortSelection.direction === "desc" ? "descending" : "ascending") +
        ")";
    } else {
      sortIndicator.textContent = "↕";
      sortIndicator.title = "Manual order";
    }
    heading.append(nameSpan);
    if (headerLabels.kindBadge) {
      const kindBadge = document.createElement("span");
      kindBadge.className = "badge kind";
      kindBadge.textContent = headerLabels.kindBadge;
      heading.append(kindBadge);
    }
    heading.append(countBadge);
    heading.append(sortIndicator);

    // Column controls: collapse to a narrow rail, inline rename, and
    // display-reorder via list position (swap positions with the
    // neighbour). Rename/reorder are hidden in the All-projects view:
    // its columns are synthetic (one per kind) with no single list to
    // patch. Collapse works everywhere (local preference).
    const headActions = document.createElement("span");
    headActions.className = "column-head-actions";

    const collapseBtn = document.createElement("button");
    collapseBtn.type = "button";
    collapseBtn.className = "column-collapse-btn";
    collapseBtn.textContent = collapsed ? "▸" : "▾";
    collapseBtn.title = collapsed ? "Expand column" : "Collapse column";
    collapseBtn.setAttribute("aria-expanded", String(!collapsed));
    collapseBtn.setAttribute("aria-label", (collapsed ? "Expand" : "Collapse") + " column " + (list.name || list.kind || ""));
    collapseBtn.addEventListener("click", () => {
      const nowCollapsed = !column.classList.contains("column-collapsed");
      column.classList.toggle("column-collapsed", nowCollapsed);
      column.dataset.collapsed = String(nowCollapsed);
      column.setAttribute("data-collapsed", String(nowCollapsed));
      setColumnCollapsed(list.id, nowCollapsed);
      collapseBtn.textContent = nowCollapsed ? "▸" : "▾";
      collapseBtn.title = nowCollapsed ? "Expand column" : "Collapse column";
      collapseBtn.setAttribute("aria-expanded", String(!nowCollapsed));
    });
    headActions.appendChild(collapseBtn);

    if (!isAllProjectsView) {
      // Display-reorder: swap this list's position with its neighbour.
      async function moveColumn(direction) {
        const neighbour = lists[listIndex + direction];
        if (!neighbour) return;
        try {
          await fetchJson(`/api/lists/${list.id}`, jsonOptions("PATCH", { position: neighbour.position ?? 0 }));
          await fetchJson(`/api/lists/${neighbour.id}`, jsonOptions("PATCH", { position: list.position ?? 0 }));
          await loadBoard(currentProjectId);
        } catch (e) {
          setMessage("Failed to reorder column: " + e.message);
        }
      }
      const moveLeftBtn = document.createElement("button");
      moveLeftBtn.type = "button";
      moveLeftBtn.className = "column-move-left-btn";
      moveLeftBtn.textContent = "‹";
      moveLeftBtn.title = "Move column left";
      moveLeftBtn.setAttribute("aria-label", "Move column left");
      moveLeftBtn.disabled = listIndex === 0;
      moveLeftBtn.addEventListener("click", () => moveColumn(-1));
      const moveRightBtn = document.createElement("button");
      moveRightBtn.type = "button";
      moveRightBtn.className = "column-move-right-btn";
      moveRightBtn.textContent = "›";
      moveRightBtn.title = "Move column right";
      moveRightBtn.setAttribute("aria-label", "Move column right");
      moveRightBtn.disabled = listIndex === lists.length - 1;
      moveRightBtn.addEventListener("click", () => moveColumn(1));
      headActions.append(moveLeftBtn, moveRightBtn);

      // Inline rename (display name only; the server never changes kind).
      const renameBtn = document.createElement("button");
      renameBtn.type = "button";
      renameBtn.className = "column-rename-btn";
      renameBtn.textContent = "✎";
      renameBtn.title = "Rename column";
      renameBtn.setAttribute("aria-label", "Rename column");
      renameBtn.addEventListener("click", () => {
        if (isAllProjectsView) return;
        const input = document.createElement("input");
        input.type = "text";
        input.className = "column-rename-input";
        input.value = list.name || list.kind || "";
        input.maxLength = 80;
        input.setAttribute("aria-label", "Column name");
        const saveBtn = document.createElement("button");
        saveBtn.type = "button";
        saveBtn.className = "column-rename-save-btn";
        saveBtn.textContent = "Save";
        saveBtn.title = "Save column name";
        const cancelBtn = document.createElement("button");
        cancelBtn.type = "button";
        cancelBtn.className = "column-rename-cancel-btn";
        cancelBtn.textContent = "Cancel";
        cancelBtn.title = "Cancel rename";
        let settled = false;
        function cancelRename() {
          if (settled) return;
          settled = true;
          if (currentBoard) renderBoard(currentBoard);
        }
        async function saveRename() {
          if (settled) return;
          const newName = input.value.trim();
          if (!newName || newName === (list.name || "")) { cancelRename(); return; }
          settled = true;
          try {
            await fetchJson(`/api/lists/${list.id}`, jsonOptions("PATCH", { name: newName }));
            await loadBoard(currentProjectId);
          } catch (e) {
            setMessage("Failed to rename column: " + e.message);
            if (currentBoard) renderBoard(currentBoard);
          }
        }
        saveBtn.addEventListener("click", saveRename);
        cancelBtn.addEventListener("click", cancelRename);
        input.addEventListener("keydown", (event) => {
          if (event.key === "Enter") { event.preventDefault(); saveRename(); }
          else if (event.key === "Escape") { event.preventDefault(); cancelRename(); }
        });
        nameSpan.replaceWith(input, saveBtn, cancelBtn);
        input.focus();
        input.select();
      });
      headActions.appendChild(renameBtn);
    }
    heading.appendChild(headActions);
    column.appendChild(heading);

    const cardsEl = document.createElement("div");
    cardsEl.className = "cards";
    for (const card of cards) {
      cardsEl.appendChild(renderCard(card, { showProject: isAllProjectsView }));
    }
    if (filtersActive && cards.length === 0) {
      const empty = document.createElement("div");
      empty.className = "board-filter-empty filter-empty";
      empty.textContent = "No cards match the current filters.";
      cardsEl.appendChild(empty);
    }
    column.appendChild(cardsEl);

    // Drag & drop: highlight on dragover, perform move on drop. Dragging is
    // disabled in the All-projects view (a drop there could otherwise move
    // a card across projects, which the API rejects); see renderCard.
    column.addEventListener("dragover", (event) => {
      event.preventDefault();
      if (isAllProjectsView) {
        if (event.dataTransfer) event.dataTransfer.dropEffect = "none";
        return;
      }
      column.classList.add("drag-over");
      if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
    });
    column.addEventListener("dragleave", () => {
      column.classList.remove("drag-over");
    });
    column.addEventListener("drop", async (event) => {
      event.preventDefault();
      column.classList.remove("drag-over");
      const cardId =
        (event.dataTransfer && event.dataTransfer.getData("text/plain")) || draggedCardId;
      if (!cardId) return;
      const draggedCard = findCardOnBoard(cardId);
      if (isAllProjectsView) {
        // Explicitly refused rather than silently moving across projects.
        setMessage(
          "Dragging is disabled in the All projects view. Open the card's project to move it between lists."
        );
        return;
      }
      if (
        draggedCard &&
        columnProjectId &&
        wouldMoveAcrossProjects(draggedCard, columnProjectId)
      ) {
        if (confirmCrossProjectMove(draggedCard, columnProjectId)) {
          setMessage(
            "Cross-project moves are disabled: a card can only move between lists in its own project."
          );
        }
        return;
      }
      // Announce/clear filters before drag completes, so a move made from a
      // filtered board cannot break card ordering (see dragstart handler).
      if (hasActiveBoardFilters()) {
        announceAndClearFiltersBeforeDrag();
        pendingFilterClearBeforeDrag = null;
      }
      // Render the move immediately (optimistic) so the card changes column
      // at once, then persist it; the reload after the PATCH reconciles with
      // the server. Bumping the generation invalidates any board snapshot
      // already in flight from before the move.
      const optimistic = boardOptimisticMoveCard(currentBoard, cardId, list.id);
      if (optimistic) {
        // The re-render below replaces the drag source, so its dragend may
        // never fire: clear the drag state here instead of leaking it.
        draggedCardId = null;
        boardLoadGeneration += 1;
        renderBoard(currentBoard);
      }
      try {
        await fetchJson(`/api/cards/${cardId}`, jsonOptions("PATCH", { list_id: list.id }));
      } catch (e) {
        if (optimistic && boardOptimisticMoveRestore(currentBoard, optimistic)) {
          renderBoard(currentBoard);
        }
        setMessage("Failed to move card: " + e.message);
        return;
      }
      await loadBoard(currentProjectId);
    });

    // Per-column quick-add. Hidden in the All-projects view: synthetic
    // columns have no single project to create the card in.
    const quickAdd = document.createElement("div");
    quickAdd.className = "quick-add";
    quickAdd.hidden = isAllProjectsView;
    const input = document.createElement("input");
    input.type = "text";
    input.placeholder = "New card title…";
    const addBtn = document.createElement("button");
    addBtn.type = "button";
    addBtn.textContent = "Add";
    async function submitQuickAdd() {
      const title = input.value.trim();
      if (!title || !currentProjectId || isAllProjectsView) return;
      try {
        await fetchJson("/api/cards", jsonOptions("POST", {
          project_id: currentProjectId,
          title: title,
          list_id: list.id,
        }));
        input.value = "";
        await loadBoard(currentProjectId);
      } catch (e) {
        setMessage("Failed to create card: " + e.message);
      }
    }
    addBtn.addEventListener("click", submitQuickAdd);
    input.addEventListener("keydown", (event) => {
      if (event.key === "Enter") { event.preventDefault(); submitQuickAdd(); }
    });
    quickAdd.append(input, addBtn);
    column.appendChild(quickAdd);

    columnsEl.appendChild(column);
  }
  updateBoardFiltersStatus(visibleCount, totalCount);
  renderBoardSortControls();
}

// BEGIN quick-view-pure
// Pure, DOM-free quick-view helpers. tests/quick_view_pure.rs extracts this
// block and executes it with node/gjs, so keep it self-contained: no DOM and
// no other app.js helpers.
function qvString() {
  for (let i = 0; i < arguments.length; i += 1) {
    const value = arguments[i];
    if (typeof value === "string" && value.trim()) return value.trim();
  }
  return "";
}

function quickViewTicketKey(card) {
  if (!card || typeof card !== "object") return "";
  return qvString(card.ticket_key, card.ticketKey, card.key, card.slug);
}

// Local, maintainable model-logo registry: provider id -> badge identity and
// a tiny inline mark. Never an external image URL, so a missing network or a
// renamed provider can never break the quick view; unknown providers fall
// back to initials.
const MODEL_LOGO_INFO = {
  anthropic: { label: "Anthropic", initials: "A", color: "#d97757", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M8 1.5 14.5 14h-3.2L8 6.7 4.7 14H1.5Z" fill="currentColor"/></svg>' },
  openai: { label: "OpenAI", initials: "O", color: "#10a37f", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M8 1.2 14 4.6v6.8L8 14.8 2 11.4V4.6Z" fill="none" stroke="currentColor" stroke-width="1.6"/></svg>' },
  google: { label: "Google", initials: "G", color: "#4285f4", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="6" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M8 8h5" stroke="currentColor" stroke-width="1.6"/></svg>' },
  openrouter: { label: "OpenRouter", initials: "OR", color: "#6467f2", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M2 8h12M8 2v12" stroke="currentColor" stroke-width="1.4"/><circle cx="8" cy="8" r="2.4" fill="currentColor"/></svg>' },
  deepseek: { label: "DeepSeek", initials: "DS", color: "#4d6bfe", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M2 10c2-5 8-7 12-4-2 0-3 1-4 2 1 1 2 2 2 4-3 1-7 0-10-2Z" fill="currentColor"/></svg>' },
  meta: { label: "Meta", initials: "M", color: "#0866ff", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M2 9c1-4 3-5 5-4 1 0 2 2 3 4 1-2 2-4 3-4 2-1 3 0 3 4 0 3-2 4-3 3-1 0-2-2-3-4-1 2-2 4-3 4-2 1-3 0-3-3Z" fill="currentColor"/></svg>' },
  mistral: { label: "Mistral", initials: "Mi", color: "#ff7000", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M2 13V5l2-2h2v3h4V3h2l2 2v8Z" fill="currentColor"/></svg>' },
  qwen: { label: "Qwen", initials: "Q", color: "#615ced", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="5.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M9 9l3 3" stroke="currentColor" stroke-width="1.8"/></svg>' },
  xai: { label: "xAI", initials: "X", color: "#cbd5e1", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M3 3l10 10M13 3 3 13" stroke="currentColor" stroke-width="1.8"/></svg>' },
  subq: { label: "SubQ", initials: "S", color: "#0ea5e9", svg: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M11 5c-1-1-2.5-1.4-4-1-2 .6-3 2-2.4 4 .5 1.6 2 2.4 4 2.4 1.6 0 3-.6 3.6-1.8" fill="none" stroke="currentColor" stroke-width="1.8"/></svg>' },
};

function modelLogoInfo(providerId, modelId) {
  const provider = String(providerId || "").trim().toLowerCase();
  const model = String(modelId || "").trim();
  const known = MODEL_LOGO_INFO[provider];
  if (known) {
    return {
      key: provider,
      label: known.label,
      initials: known.initials,
      color: known.color,
      svg: known.svg,
      fallback: false,
    };
  }
  const initials = ((provider ? provider[0] : "?") + (model ? model[0] : "")).toUpperCase();
  return {
    key: provider || "unknown",
    label: provider ? provider + (model ? " · " + model : "") : (model || "unknown model"),
    initials: initials || "?",
    color: "#6b7280",
    svg: "",
    fallback: true,
  };
}

function quickViewRoleLabel(role) {
  if (role === "implementer") return "Implementer";
  if (role === "reviewer") return "Reviewer";
  if (role === "subagent") return "Subagent";
  return "Agent";
}

const QUICK_VIEW_RUNNING_STATUSES = ["running", "active", "in_progress", "reviewing", "pending"];

function quickViewNodeRunning(node) {
  if (!node) return false;
  if (node.running === true) return true;
  if (node.running === false) return false;
  const status = typeof node.status === "string" ? node.status.toLowerCase() : "";
  return QUICK_VIEW_RUNNING_STATUSES.indexOf(status) !== -1;
}

function quickViewMotionClass(running, reducedMotion) {
  if (!running) return "";
  return reducedMotion ? "running reduced-motion" : "running";
}

function qvModelLabel(node) {
  if (!node || !node.model_id) return "default model";
  const base = node.provider_id ? node.provider_id + "/" + node.model_id : node.model_id;
  return node.variant ? base + "#" + node.variant : base;
}

function qvNormalizeNode(raw, role, parentId) {
  const node = raw && typeof raw === "object" ? raw : {};
  const id = qvString(node.id, node.session_id, node.sessionId);
  return {
    id: id,
    parent_id: qvString(node.parent_id, node.parentID, node.parentId) || parentId || "",
    role: qvString(node.role) || role || "subagent",
    agent: qvString(node.agent, node.agent_slug, node.agentSlug),
    provider_id: qvString(node.provider_id, node.providerID, node.providerId),
    model_id: qvString(node.model_id, node.modelID, node.modelId),
    variant: qvString(node.variant),
    status: qvString(node.status),
    round: typeof node.round === "number" ? node.round : null,
    running: quickViewNodeRunning(node),
    children: [],
  };
}

function qvDecorateNode(node) {
  node.logo = modelLogoInfo(node.provider_id, node.model_id);
  node.role_label = quickViewRoleLabel(node.role);
  node.model_label = qvModelLabel(node);
  return node;
}

// Implementer and reviewer roots plus the nested subagent tree. Prefers the
// backend `quick_view` payload and degrades to flat card fields / live child
// ids, so old cards and old board responses still render.
function quickViewTree(card) {
  if (!card || typeof card !== "object") return [];
  const qv = card.quick_view && typeof card.quick_view === "object" ? card.quick_view : {};
  const implementerRaw = qv.implementer || {
    id: card.session_id,
    role: "implementer",
    agent: card.agent_slug,
    provider_id: card.agent_provider_id,
    model_id: card.agent_model_id,
    variant: card.agent_variant,
    running: card.session_running === true,
  };
  const implementer = qvDecorateNode(qvNormalizeNode(implementerRaw, "implementer", ""));
  implementer.running = quickViewNodeRunning(implementerRaw);

  let reviewerRaw = qv.reviewer || null;
  if (!reviewerRaw) {
    const reviewSession = card.review_session && typeof card.review_session === "object" ? card.review_session : {};
    const sessionId = qvString(card.review_session_id, card.reviewer_session_id, reviewSession.id, reviewSession.session_id);
    const agent = qvString(card.review_agent, card.reviewer_agent, reviewSession.agent);
    const status = qvString(card.review_status, reviewSession.status);
    if (sessionId || agent || status) {
      reviewerRaw = {
        id: sessionId,
        role: "reviewer",
        agent: agent,
        provider_id: qvString(card.review_provider_id, card.reviewer_provider_id, reviewSession.provider_id),
        model_id: qvString(card.review_model, card.reviewer_model, reviewSession.model),
        variant: qvString(card.review_variant, card.reviewer_variant, reviewSession.variant),
        status: status,
        round: typeof card.review_round === "number" ? card.review_round : (reviewSession.round || null),
        running: status === "reviewing",
      };
    }
  }
  let reviewer = null;
  if (reviewerRaw) {
    reviewer = qvDecorateNode(qvNormalizeNode(reviewerRaw, "reviewer", ""));
    reviewer.running = quickViewNodeRunning(reviewerRaw);
  }

  // Flatten subagent nodes (backend nested tree, flat live tree, or ids).
  const flat = [];
  function collect(nodes, parentId) {
    (Array.isArray(nodes) ? nodes : []).forEach((raw) => {
      const role = qvString(raw && raw.role) || "subagent";
      const id = qvString(raw && raw.id, raw && raw.session_id);
      if (role === "implementer") {
        collect(raw && raw.children, id || parentId);
        return;
      }
      if (role === "reviewer") return;
      flat.push(qvNormalizeNode(raw, "subagent", parentId || implementer.id));
      collect(raw && raw.children, id || parentId);
    });
  }
  collect(qv.tree, implementer.id);
  if (flat.length === 0) collect(card.live_session_tree, implementer.id);
  if (flat.length === 0 && Array.isArray(card.live_child_session_ids)) {
    card.live_child_session_ids.forEach((id) => {
      if (typeof id === "string" && id) {
        flat.push(qvNormalizeNode({ id: id, running: true }, "subagent", implementer.id));
      }
    });
  }
  const byId = {};
  flat.forEach((node) => { if (node.id) byId[node.id] = node; });
  flat.forEach((node) => {
    const parent = (node.parent_id && byId[node.parent_id]) || implementer;
    parent.children.push(qvDecorateNode(node));
  });
  return reviewer ? [implementer, reviewer] : [implementer];
}

function quickViewTreeRunning(nodes) {
  return (Array.isArray(nodes) ? nodes : []).some((node) => {
    if (!node) return false;
    return node.running === true || quickViewTreeRunning(node.children);
  });
}
// END quick-view-pure

function landingShortCommit(card) {
  return ((card && card.landing_commit) || "").slice(0, 7);
}

function reviewBadgeText(card) {
  const status = card && card.review_status;
  const verdict = card && card.review_verdict;
  if (!status && !verdict) return "";
  if (status === "reviewing") {
    const stale = !!(card.review && card.review.stale);
    if (stale) return "AI reviewing… (stale, recovering)";
    return "AI reviewing…";
  }
  if (status === "failed") return "AI review failed";
  if (status === "needs_human") {
    return verdict === "request_changes" ? "AI: changes — needs human" : "AI needs human";
  }
  if (status === "request_changes") return "AI requested changes";
  if (status === "approved") {
    return verdict === "approve" ? "AI approved" : "AI review approved";
  }
  if (verdict === "approve") return "AI approved";
  if (verdict === "request_changes") return "AI requested changes";
  if (verdict === "needs_human") return "AI needs human";
  return "Review: " + String(status || verdict);
}

// First non-empty trimmed string among the candidates (card fields are
// additive: the canonical key plus legacy aliases and nested objects).
function firstString(...candidates) {
  for (const raw of candidates) {
    if (typeof raw === "string" && raw.trim()) return raw.trim();
  }
  return "";
}

function reviewerSessionId(card) {
  if (!card) return "";
  const reviewSession = card.review_session || {};
  const review = card.review || {};
  return firstString(
    card.review_session_id,
    card.reviewer_session_id,
    review.session_id,
    reviewSession.session_id,
    reviewSession.id
  );
}

function reviewerSessionMeta(card) {
  if (!card) return "";
  const reviewSession = card.review_session || {};
  const review = card.review || {};
  const agent = firstString(
    card.review_agent,
    card.reviewer_agent,
    reviewSession.agent,
    review.agent
  );
  const provider = firstString(
    card.review_provider_id,
    card.reviewer_provider_id,
    reviewSession.provider_id,
    review.provider_id
  );
  const model = firstString(
    card.review_model,
    card.reviewer_model,
    reviewSession.model,
    review.model
  );
  const variant = firstString(
    card.review_variant,
    card.reviewer_variant,
    reviewSession.variant,
    review.variant
  );
  const modelLabel = model ? formatProviderModel(provider, model, variant) : "";
  const agentLabel = agent && agent !== "reviewer" ? "reviewer " + agent : "reviewer";
  const parts = [agentLabel + (modelLabel ? " · " + modelLabel : "")];
  const rounds = Number(
    card.review_rounds ?? card.review_round ?? reviewSession.rounds ?? review.rounds
  );
  if (Number.isFinite(rounds) && rounds > 0) parts.push("round " + String(rounds));
  return parts.join(" · ");
}

function reviewDrawerText(card) {
  if (!card || (!card.review_status && !card.review_verdict)) return "";
  const parts = [];
  const text = reviewBadgeText(card);
  if (text) parts.push(text);
  if (card.review_agent) {
    let reviewer = card.review_agent;
    if (card.review_model) {
      reviewer +=
        " (" +
        formatProviderModel(card.review_provider_id, card.review_model, card.review_variant) +
        ")";
    }
    parts.push("reviewer " + reviewer);
  }
  if (card.review_rounds != null && Number(card.review_rounds) > 0) {
    parts.push("round " + String(card.review_rounds));
  }
  if (card.review_feedback) parts.push("feedback: " + String(card.review_feedback));
  if (card.review_error) parts.push("error: " + String(card.review_error));
  return parts.join(" · ");
}

function landingDrawerText(card) {
  const status = card && card.landing_status;
  const branch = (card && card.landing_branch) || "ticket branch";
  if (status === "landing") {
    return "Merging in progress — merging " + branch + " and running tests…";
  }
  if (status === "failed") {
    return "Merge failed — see comments below.";
  }
  if (status === "needs-input") {
    return "Merge needs your decision — choose below or see the merge comment.";
  }
  if (status === "landed") {
    const short = landingShortCommit(card);
    if (short) {
      return "Merged " + branch + " as " + short;
    }
    if (card.landing_branch) {
      return "Merged " + card.landing_branch;
    }
    return "Merged";
  }
  return "";
}

function landingPreviewText(preview) {
  if (!preview) return "";
  if (preview.available === false) {
    return "Needs input: " + (preview.reason || preview.status || "no confident merge plan");
  }
  const lines = [];
  lines.push("Strategy: " + (preview.strategy || "discover"));
  lines.push("Branch: " + (preview.branch || "ticket branch"));
  lines.push(
    "Worktree: clean " +
      (preview.require_clean_worktree ? "required" : "not required") +
      "; commits ahead " +
      (preview.require_commits_ahead ? "required" : "not required")
  );
  if (preview.pre_landing_command) lines.push("Pre-merge hook: " + preview.pre_landing_command);
  if (preview.post_landing_command) lines.push("Post-merge hook: " + preview.post_landing_command);
  if (preview.post_landing_prompt) {
    lines.push(
      "Post-merge agent: " +
        preview.post_landing_prompt +
        " (" + (preview.post_landing_session || "existing") + " session)"
    );
  }
  const tests = preview.effective_test_commands || preview.test_commands || [];
  if (tests.length) lines.push("Test command(s): " + tests.join("; "));
  if (preview.test_working_directory_resolved) {
    lines.push(
      "Test working directory: " + preview.test_working_directory_resolved +
        (preview.test_working_directory ? " (" + preview.test_working_directory + ")" : "")
    );
  }
  if (preview.effective_custom_command) {
    lines.push("Merge command: " + preview.effective_custom_command);
  }
  if (preview.dirty_main_policy) lines.push("Dirty main policy: " + preview.dirty_main_policy);
  const steps = preview.steps || [];
  if (steps.length) {
    lines.push("Expected steps:");
    for (const step of steps) lines.push(" - " + step);
  }
  const commands = preview.commands || [];
  if (commands.length) {
    lines.push("Commands: " + commands.join(" | "));
  }
  return lines.join("\n");
}

async function updateDrawerLandingPreview(card) {
  const row = $("drawer-landing-preview-row");
  const textEl = $("drawer-landing-preview-text");
  if (!row || !textEl) return;
  const kind = cardKindOf(card);
  if (kind !== "review") {
    row.hidden = true;
    textEl.textContent = "";
    return;
  }
  let preview = card && card.landing_preview;
  if (!preview && card && card.id) {
    try {
      preview = await fetchJson(`/api/cards/${card.id}/landing-preview`);
    } catch (e) {
      preview = null;
    }
  }
  if (!currentCard || String(currentCard.id) !== String(card.id)) return;
  const text = landingPreviewText(preview);
  textEl.textContent = text;
  row.hidden = !text;
}

function updateDrawerLandingRow(card) {
  const row = $("drawer-landing-row");
  const textEl = $("drawer-landing-text");
  const status = card && card.landing_status;
  if (row) row.hidden = !status;
  if (textEl) textEl.textContent = status ? landingDrawerText(card) : "";
  const approveBtn = $("drawer-approve-btn");
  if (approveBtn) {
    if (status === "landing") {
      approveBtn.disabled = true;
      approveBtn.textContent = "Merging…";
    } else {
      approveBtn.disabled = false;
      approveBtn.textContent = "Approve";
    }
  }
  const choiceRow = $("drawer-landing-choice");
  if (choiceRow) choiceRow.hidden = status !== "needs-input";
  updateDrawerReviewRow(card);
}

function updateDrawerReviewRow(card) {
  const row = $("drawer-review-row");
  const textEl = $("drawer-review-text");
  const text = reviewDrawerText(card);
  const sessionId = reviewerSessionId(card);
  if (row) row.hidden = !text && !sessionId;
  if (textEl) textEl.textContent = text;
  const sessionBtn = $("drawer-review-session-btn");
  if (sessionBtn) {
    if (sessionId) {
      sessionBtn.hidden = false;
      sessionBtn.disabled = false;
      sessionBtn.textContent = "Jump into reviewer session";
      sessionBtn.title = "Open the AI reviewer session transcript";
    } else {
      sessionBtn.hidden = true;
      sessionBtn.disabled = true;
      sessionBtn.textContent = "Jump into reviewer session";
      sessionBtn.title = "";
    }
  }
}

function stopLandingPoll() {
  if (landingPollTimer) {
    clearInterval(landingPollTimer);
    landingPollTimer = null;
  }
}

function pollLanding(cardId) {
  stopLandingPoll();
  let inFlight = false;
  landingPollTimer = setInterval(async () => {
    if (inFlight) return;
    if (!currentCard || String(currentCard.id) !== String(cardId)) {
      stopLandingPoll();
      return;
    }
    inFlight = true;
    try {
      let updated;
      try {
        updated = await fetchJson(`/api/cards/${cardId}`);
      } catch (e) {
        return;
      }
      if (!updated || !currentCard || String(currentCard.id) !== String(cardId)) return;
      currentCard = updated;
      updateDrawerLandingRow(updated);
      if (updated.landing_status === "landed") {
        stopLandingPoll();
        await loadBoard(currentProjectId);
        setMessage("Merged " + landingShortCommit(updated) + " — card moved to Done");
        const approveBtn = $("drawer-approve-btn");
        if (approveBtn) {
          approveBtn.disabled = false;
          approveBtn.textContent = "Approve";
        }
        closeDrawer();
      } else if (updated.landing_status === "failed") {
        stopLandingPoll();
        await loadComments(updated);
        await loadBoard(currentProjectId);
        updateDrawerLandingRow(updated);
        setMessage("Merge failed — see comments below.");
      } else if (updated.landing_status === "needs-input") {
        stopLandingPoll();
        await loadComments(updated);
        await loadBoard(currentProjectId);
        updateDrawerLandingRow(updated);
        setMessage("Merge needs your decision — choose in the drawer or see the merge comment.");
      }
    } finally {
      inFlight = false;
    }
  }, 2000);
}

// True when the card sits on the board's In Progress list. `list_kind` is
// authoritative; `kind` is the fallback for payloads carrying only the
// legacy field.
function cardIsInProgress(card) {
  return (
    !!card && (card.list_kind === "in_progress" || card.kind === "in_progress")
  );
}

// Authoritative running signal for a card: the server's `session_running`
// flag (session assigned + card In Progress), or the In Progress list plus a
// session id as a fallback for payloads without the flag. Stale child-session
// ids and historical tool-part statuses are never liveness on their own.
function cardSessionRunning(card) {
  if (!card) return false;
  return card.session_running === true || (!!card.session_id && cardIsInProgress(card));
}

function renderCard(card, options) {
  const opts = options || {};
  const showProject = opts.showProject || isAllProjectsView || !!card.project_name;
  const el = document.createElement("article");
  const sourceSessionId = card.source_session_id || card.sourceSessionId || "";
  // Animated border while the card's session is running (see
  // cardSessionRunning). Live descendant (subagent child) sessions only
  // indicate real work while the card is in the In Progress list; stale
  // stored child ids on Review (or other settled) cards must not make them
  // pulse as running.
  const liveChildSessionIds =
    cardIsInProgress(card) && Array.isArray(card.live_child_session_ids)
      ? card.live_child_session_ids.filter((id) => typeof id === "string" && id)
      : [];
  const sessionRunning = cardSessionRunning(card);
  el.className =
    "card" +
    (isAllProjectsView ? " all-projects-card" : "") +
    (sourceSessionId ? " from-session source-session-linked" : "") +
    (sessionRunning ? " card-running session-running" : "") +
    (highlightedCardId && String(card.id) === String(highlightedCardId)
      ? " highlighted-card highlight-source-session"
      : "");
  if (sessionRunning) {
    el.dataset.sessionRunning = "true";
    el.setAttribute("data-session-running", "true");
  }
  // Dragging is disabled in the All-projects view (moves across projects
  // are refused there; see the column drop handler).
  el.draggable = !isAllProjectsView;
  if (isAllProjectsView) el.classList.add("drag-disabled");
  el.dataset.cardId = card.id;
  el.setAttribute("data-card-id", card.id);
  if (card.project_id) {
    el.dataset.projectId = card.project_id;
    el.setAttribute("data-project-id", card.project_id);
  }
  if (isAllProjectsView) {
    el.title = "Dragging is disabled in the All projects view — open a project to move this card.";
  }

  const title = document.createElement("div");
  title.className = "card-title";
  title.textContent = card.title || "(untitled)";
  el.appendChild(title);

  const meta = document.createElement("div");
  meta.className = "card-meta";
  if (showProject) {
    // In the All-projects view every card shows its project.
    const projectBadge = document.createElement("span");
    projectBadge.className = "badge card-project project-badge project";
    projectBadge.dataset.projectId = card.project_id || "";
    projectBadge.setAttribute("data-project-id", card.project_id || "");
    projectBadge.textContent = projectNameForCard(card) || card.project_id || "";
    meta.appendChild(projectBadge);
  }
  if (sessionRunning) {
    const runningBadge = document.createElement("span");
    runningBadge.className = "badge running-badge";
    runningBadge.textContent = "● running";
    runningBadge.title = "Session running";
    meta.appendChild(runningBadge);
  }
  if (liveChildSessionIds.length > 0) {
    const childBadge = document.createElement("span");
    childBadge.className = "badge child-session-badge";
    childBadge.textContent =
      "● " + liveChildSessionIds.length + " subagent" + (liveChildSessionIds.length === 1 ? "" : "s") + " running";
    childBadge.title = "Live subagent sessions: " + liveChildSessionIds.join(", ");
    childBadge.dataset.liveChildSessions = liveChildSessionIds.join(",");
    meta.appendChild(childBadge);
  }
  if (card.session_id) {
    const jumpBtn = document.createElement("button");
    jumpBtn.type = "button";
    jumpBtn.className = "card-session-jump-btn card-chat-btn";
    jumpBtn.textContent = "Jump into session";
    jumpBtn.title = "Open the agent session chat";
    jumpBtn.setAttribute("data-card-id", card.id);
    jumpBtn.addEventListener("click", async (event) => {
      event.stopPropagation();
      event.preventDefault();
      await openCardSessionChat(card);
    });
    meta.appendChild(jumpBtn);
  }
  if (card.ticket_key) {
    const ticketBadge = document.createElement("span");
    ticketBadge.className = "badge ticket-key-badge";
    ticketBadge.textContent = card.ticket_key;
    ticketBadge.title = card.ticket_key;
    meta.appendChild(ticketBadge);
  }
  if (card.priority) {
    const badge = document.createElement("span");
    badge.className = "badge priority-" + card.priority;
    badge.textContent = card.priority;
    meta.appendChild(badge);
  }
  for (const label of parseCommaList(labelsToText(card.labels))) {
    const badge = document.createElement("span");
    badge.className = "badge label";
    badge.textContent = label;
    meta.appendChild(badge);
  }
  if (card.agent_slug || card.agent_id || card.pinned_agent_id || card.model_id || card.pinned_model_id) {
    const badge = document.createElement("span");
    badge.className = "badge agent-model-badge";
    badge.setAttribute("data-indicator", "agent_model_badge");
    const slug =
      card.agent_slug ||
      (card.pinned_agent_id ? "pinned agent" : card.agent_id) ||
      "ticket model";
    badge.textContent = slug + " · " + cardModelLabel(card);
    meta.appendChild(badge);
  }
  if (card.attempts) {
    const badge = document.createElement("span");
    badge.className = "badge";
    badge.textContent = "attempts: " + card.attempts;
    meta.appendChild(badge);
  }
  const checklist = cardChecklistProgress(card);
  if (checklist.total > 0) {
    const badge = document.createElement("span");
    badge.className =
      "badge checklist-progress" +
      (checklist.done === checklist.total ? " checklist-complete" : "");
    badge.textContent = "☑ " + checklist.done + "/" + checklist.total;
    badge.title =
      "Checklist: " + checklist.done + " of " + checklist.total + " done";
    badge.setAttribute("data-checklist-done", String(checklist.done));
    badge.setAttribute("data-checklist-total", String(checklist.total));
    meta.appendChild(badge);
  }
  const attachmentCount =
    Number(card.attachment_count) ||
    (Array.isArray(card.attachments) ? card.attachments.length : 0);
  if (attachmentCount > 0) {
    const badge = document.createElement("span");
    badge.className = "badge attachment-badge attachment-count-badge";
    badge.textContent = "🖼 " + attachmentCount;
    badge.title = attachmentCount + (attachmentCount === 1 ? " attachment" : " attachments");
    badge.setAttribute("data-attachment-count", String(attachmentCount));
    meta.appendChild(badge);
  }
  const linksBadgeText = cardLinkBadgeText(card);
  if (linksBadgeText) {
    const linksCount = cardLinksOf(card).length;
    const badge = document.createElement("span");
    badge.className = "badge card-links-badge";
    badge.textContent = linksBadgeText;
    badge.title = linksCount + (linksCount === 1 ? " link" : " links");
    meta.appendChild(badge);
  }
  if (card.permission_pending) {
    const badge = document.createElement("span");
    badge.className = "badge permission-badge";
    badge.textContent = "Waiting for permission";
    badge.title = card.permission_request_id
      ? "Waiting for permission: " + card.permission_request_id
      : "Waiting for permission";
    meta.appendChild(badge);
  }
  if (card.warning) {
    const badge = document.createElement("span");
    badge.className = "badge warning";
    badge.textContent = card.warning;
    badge.title = card.warning;
    meta.appendChild(badge);
  }
  if (card.last_error) {
    // Blocked cards carry their reason here — most importantly a pending
    // agent question, so it is visible on the board face, not just in
    // the drawer after opening the card.
    const isQuestion = /question/i.test(String(card.last_error));
    const badge = document.createElement("span");
    badge.className = "badge error-badge" + (isQuestion ? " question-badge" : "");
    badge.textContent = (isQuestion ? "❓ " : "") + card.last_error;
    badge.title = card.last_error;
    meta.appendChild(badge);
  }
  if (card.landing_status) {
    const badge = document.createElement("span");
    let variant = "";
    let text = String(card.landing_status);
    if (card.landing_status === "landing") {
      text = "Merging…";
    } else if (card.landing_status === "failed") {
      variant = " landing-badge-failed";
      text = "Merge failed";
    } else if (card.landing_status === "landed") {
      variant = " landing-badge-ok ok";
      const short = landingShortCommit(card);
      text = short ? "Merged " + short : "Merged";
    } else if (card.landing_status === "needs-input") {
      text = "Merge needs input";
    }
    badge.className = "badge landing-badge" + variant;
    badge.textContent = text;
    meta.appendChild(badge);
  }
  const reviewText = reviewBadgeText(card);
  if (reviewText) {
    const badge = document.createElement("span");
    badge.className = "badge review-badge";
    badge.textContent = reviewText;
    const detail = reviewDrawerText(card);
    if (detail) badge.title = detail;
    meta.appendChild(badge);
  }
  if (sourceSessionId) {
    const sourceBadge = document.createElement("span");
    sourceBadge.className = "badge source-session-badge";
    sourceBadge.textContent = "from session " + sourceSessionId;
    sourceBadge.title = "Source session: " + sourceSessionId;
    meta.appendChild(sourceBadge);
  }
  el.appendChild(meta);

  // Agent / subagent indicators folded into the ticket card itself:
  // implementer/reviewer roots plus nested subagent children (only on In
  // Progress cards — stale liveness stored on Review/etc never surfaces).
  const quickInProgress = cardIsInProgress(card);
  const reducedMotion =
    typeof window !== "undefined" && window.matchMedia
      ? window.matchMedia("(prefers-reduced-motion: reduce)").matches
      : false;
  const hasAgentTreeData = !!(
    card.session_id ||
    card.agent_slug ||
    card.agent_id ||
    card.review_session_id ||
    card.review_agent ||
    card.review_status ||
    card.review_session ||
    (Array.isArray(card.live_child_session_ids) &&
      card.live_child_session_ids.length > 0) ||
    (Array.isArray(card.live_session_tree) && card.live_session_tree.length > 0) ||
    (card.quick_view &&
      (card.quick_view.implementer ||
        card.quick_view.reviewer ||
        (Array.isArray(card.quick_view.tree) && card.quick_view.tree.length > 0)))
  );
  function cardAgentNodeHtml(node) {
    if (!node) return "";
    const logo = modelLogoInfo(node.provider_id, node.model_id);
    const roleLabel = quickViewRoleLabel(node.role);
    const nodeRunning = quickInProgress && node.running === true;
    const motionClass = quickViewMotionClass(nodeRunning, reducedMotion);
    const classes = "card-agent-node" + (motionClass ? " " + motionClass : "");
    const agentName = node.agent || "agent";
    const modelLabel = node.model_label || "default model";
    const label =
      roleLabel + ": " + agentName + " · " + modelLabel +
      (nodeRunning ? " · running" : " · idle");
    let html =
      '<span class="' + classes + '" data-role="' +
      escapeHtml(node.role || "agent") + '" data-session-id="' +
      escapeHtml(node.id || "") + '" title="' + escapeHtml(label) +
      '" aria-label="' + escapeHtml(label) + '">' +
      '<span class="card-agent-connector" aria-hidden="true"></span>' +
      '<span class="model-logo' + (logo.fallback ? " model-logo-fallback" : "") +
      '" style="--model-logo-color:' + escapeHtml(logo.color) +
      '" title="' + escapeHtml(logo.label) + '" aria-label="' +
      escapeHtml(logo.label) + '">' +
      (logo.svg || escapeHtml(logo.initials)) + "</span>" +
      '<span class="card-agent-meta">' +
      '<span class="card-agent-role">' + escapeHtml(roleLabel) + "</span>" +
      '<span class="card-agent-name">' + escapeHtml(agentName) + "</span>" +
      '<span class="card-agent-model">' + escapeHtml(modelLabel) + "</span>" +
      (node.round
        ? '<span class="card-agent-round">round ' + escapeHtml(String(node.round)) + "</span>"
        : "") +
      "</span>" +
      (nodeRunning
        ? '<span class="card-agent-running-dot" aria-label="running"></span>'
        : "");
    const children =
      quickInProgress && Array.isArray(node.children) ? node.children : [];
    if (children.length > 0) {
      html +=
        '<span class="card-agent-children">' +
        children.map((child) => cardAgentNodeHtml(child)).join("") +
        "</span>";
    }
    html += "</span>";
    return html;
  }
  if (quickInProgress && hasAgentTreeData) {
    const quickTree = quickViewTree(card);
    if (quickTree.length > 0) {
      const quickTicketKey = quickViewTicketKey(card);
      const treeEl = document.createElement("div");
      treeEl.className = "card-agent-tree";
      treeEl.title = quickTicketKey ? "Agents · " + quickTicketKey : "Agents";
      treeEl.innerHTML = quickTree.map((node) => cardAgentNodeHtml(node)).join("");
      el.appendChild(treeEl);
    }
  }

  if (card.description) {
    // Render a short Markdown preview (escaped first inside markdownLite) so
    // the card face shows formatted text instead of literal `**`/`- [ ]`
    // syntax while long descriptions stay compact. The drawer keeps the full
    // saved description.
    const desc = document.createElement("div");
    desc.className = "card-description markdown-lite";
    const preview = cardDescriptionPreview(card.description);
    desc.innerHTML = markdownLite(preview);
    el.appendChild(desc);
  }

  el.addEventListener("dragstart", (event) => {
    if (isAllProjectsView) {
      // Disabled: refuse the drag instead of letting it target another
      // project's list (dragging across projects in this view).
      event.preventDefault();
      setMessage(
        "Dragging is disabled in the All projects view. Open a project to move cards between lists."
      );
      return;
    }
    draggedCardId = card.id;
    // Announce/clear filters before drag: if filters are active, hidden
    // cards could corrupt drop ordering. The filters are cleared now; the
    // re-render is deferred to drop/dragend so this drag source survives.
    if (hasActiveBoardFilters()) {
      announceAndClearFiltersBeforeDrag();
    }
    if (event.dataTransfer) {
      event.dataTransfer.setData("text/plain", card.id);
      event.dataTransfer.effectAllowed = "move";
    }
  });
  el.addEventListener("dragend", () => {
    draggedCardId = null;
    // A drag that ends without a drop (e.g. cancelled) still clears the
    // filters announced at dragstart once the drag is over.
    applyPendingFilterClearBeforeDrag();
  });
  el.addEventListener("click", () => openDrawer(card));
  return el;
}

// ---------------------------------------------------------------- card drawer

function cardKindOf(card) {
  if (!currentBoard || !card) return null;
  const lists = boardLists(currentBoard);
  const found = lists.find((l) => l.id === card.list_id);
  if (found) return found.kind || null;
  // All-projects view: synthetic lists are keyed by kind ("all-<kind>"), so
  // the card's real list_id does not appear; find the list holding the card.
  const containing = lists.find((l) =>
    (Array.isArray(l.cards) ? l.cards : asArray(l, ["cards"])).some(
      (candidate) => String(candidate.id) === String(card.id)
    )
  );
  if (containing) return containing.kind || null;
  return card.list_kind || card.kind || null;
}

function drawerTicketModelValues() {
  const providerManual = $("drawer-model-provider");
  const providerSelect = $("drawer-provider-select");
  const modelManual = $("drawer-model");
  const modelSelect = $("drawer-model-select");
  const variantEl = $("drawer-model-variant");
  return {
    provider_id:
      ((providerManual && providerManual.value) || (providerSelect && providerSelect.value) || "").trim(),
    model_id:
      ((modelManual && modelManual.value) || (modelSelect && modelSelect.value) || "").trim(),
    variant: (variantEl && variantEl.value ? variantEl.value : "").trim(),
  };
}

// Payload fields for the ticket-picked model, in the spellings the API
// accepts (canonical `model_provider_id`/`model_id`/`model_variant` plus
// the unprefixed/`pinned_*` aliases). Empty values are sent as null so
// saving with both provider and model cleared removes the pick.
function drawerTicketModelPayload() {
  const values = drawerTicketModelValues();
  const provider_id = values.provider_id || null;
  const model_id = values.model_id || null;
  const variant = values.variant || null;
  return {
    provider_id,
    model_provider_id: provider_id,
    pinned_model_provider_id: provider_id,
    model_id,
    pinned_model_id: model_id,
    variant,
    model_variant: variant,
    pinned_model_variant: variant,
  };
}

function updateDrawerModelPreview() {
  const el = $("drawer-model-preview");
  if (!el) return;
  const values = drawerTicketModelValues();
  const label =
    values.provider_id || values.model_id
      ? formatProviderModel(values.provider_id || null, values.model_id || null, values.variant || null)
      : currentCard
        ? cardModelLabel(currentCard)
        : "default model";
  el.textContent = "Will run: " + label;
}

function populateDrawerProviderSelect(selected) {
  const select = $("drawer-provider-select");
  const manual = $("drawer-model-provider");
  if (!select) return;
  const previous = selected !== undefined && selected !== null ? String(selected) : (select.value || "");
  select.innerHTML = "";
  const placeholder = document.createElement("option");
  placeholder.value = "";
  placeholder.textContent = allProviders.length ? "Select provider…" : "(agent/default model)";
  select.appendChild(placeholder);
  const seen = new Set([""]);
  for (const provider of allProviders) {
    const value = provider.id || provider.providerID || provider.providerId || provider.name || "";
    if (!value || seen.has(value)) continue;
    seen.add(value);
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = provider.name || value;
    select.appendChild(opt);
  }
  if (previous && !seen.has(previous)) {
    const opt = document.createElement("option");
    opt.value = previous;
    opt.textContent = previous;
    select.appendChild(opt);
  }
  select.value = previous;
  if (manual) manual.value = previous;
}

function populateDrawerModelSelect(providerId, selected) {
  const select = $("drawer-model-select");
  const manual = $("drawer-model");
  if (!select) return;
  const previous = selected !== undefined && selected !== null ? String(selected) : (select.value || "");
  select.innerHTML = "";
  const placeholder = document.createElement("option");
  placeholder.value = "";
  placeholder.textContent = allModels.length ? "Select model…" : "(agent/default model)";
  select.appendChild(placeholder);
  const seen = new Set([""]);
  const filtered = allModels.filter((model) => {
    const owner = model.providerID || model.providerId || model.provider_id;
    if (!providerId || !owner) return true;
    return owner === providerId;
  });
  for (const model of filtered) {
    const value = model.modelID || model.modelId || model.model_id || model.id || "";
    if (!value || seen.has(value)) continue;
    seen.add(value);
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = model.name || value;
    select.appendChild(opt);
  }
  if (previous && !seen.has(previous)) {
    const opt = document.createElement("option");
    opt.value = previous;
    opt.textContent = previous;
    select.appendChild(opt);
  }
  select.value = previous;
  if (manual) manual.value = previous;
}

// Load the provider/model choices for the ticket-model picker in the
// drawer (from the card's own project) and preselect the ticket's pick.
async function loadDrawerModelOptions(card) {
  const pid = (card && card.project_id) || currentProjectId;
  if (pid) {
    try {
      await loadProvidersAndModels(pid);
    } catch (e) {
      // loadProvidersAndModels already swallows fetch errors into empty
      // lists; manual entry still works.
    }
  }
  const ticket = cardTicketModel(card);
  populateDrawerProviderSelect(ticket.provider_id);
  populateDrawerModelSelect(ticket.provider_id, ticket.model_id);
  const variantEl = $("drawer-model-variant");
  if (variantEl) variantEl.value = ticket.variant || "";
  updateDrawerModelPreview();
}

function updateDrawerPinnedAgentHint(options) {
  const el = $("drawer-pinned-agent-hint");
  if (!el) return;
  const opts = options || {};
  const select = $("drawer-pinned-agent");
  const builtinLabel = "build (built-in default)";
  const defaultLabel =
    opts.defaultLabel ||
    (select && select.dataset && select.dataset.defaultAgentLabel) ||
    builtinLabel;
  if (opts.isNewCard) {
    const selectedValue = select ? String(select.value || "") : "";
    const selectedOpt =
      select && select.options
        ? Array.from(select.options).find((option) => option.value === selectedValue)
        : null;
    const selectedLabel = selectedOpt
      ? selectedOpt.textContent
      : selectedValue || "(no pinned agent)";
    el.textContent =
      "Project default agent: " +
      defaultLabel +
      ". Selected pinned agent: " +
      selectedLabel +
      ". Change the project default in Project settings.";
  } else {
    el.textContent =
      "This card's pinned agent. New cards use the project's default agent " +
      "(configured in Project settings; default: " +
      builtinLabel +
      ").";
  }
}

async function loadNewCardDefaultAgent(projectId, agents) {
  const stillNewCardForProject = () => {
    if (currentCard || !pendingCreateFromSession) return false;
    const activeProjectId =
      pendingCreateFromSession.project_id || currentProjectId || null;
    return String(activeProjectId || "") === String(projectId || "");
  };
  if (!projectId || !stillNewCardForProject()) return;
  let settings = null;
  try {
    settings = await fetchJson(`/api/projects/${projectId}/settings`);
  } catch (e) {
    settings = null;
  }
  if (!stillNewCardForProject()) return;
  const select = $("drawer-pinned-agent");
  if (!select) return;
  const ticket =
    (settings &&
      (settings.ticket_start ||
        (settings.settings && settings.settings.ticket_start))) ||
    {};
  const desiredRaw = ticket.default_agent;
  const desired = desiredRaw == null ? "" : String(desiredRaw).trim();
  const list =
    Array.isArray(agents) && agents.length
      ? agents
      : agentsByProjectId[String(projectId)] || [];
  const options = Array.from(select.options || []);
  const optionFor = (value) =>
    options.find((option) => option.value === String(value)) || null;
  let resolvedValue = "build";
  let resolvedLabel = "build (built-in default)";
  if (desired && desired.toLowerCase() !== "build") {
    const matchedAgent = list.find((agent) => {
      if (!agent) return false;
      const id = agent.id != null ? String(agent.id) : "";
      const slug = agent.slug != null ? String(agent.slug) : "";
      return id === desired || slug === desired;
    });
    let matchedOption = null;
    if (matchedAgent) {
      const id = matchedAgent.id != null ? String(matchedAgent.id) : "";
      const slug = matchedAgent.slug != null ? String(matchedAgent.slug) : "";
      matchedOption = optionFor(id) || optionFor(slug);
    }
    if (!matchedOption) matchedOption = optionFor(desired);
    if (matchedOption) {
      resolvedValue = matchedOption.value;
      resolvedLabel = matchedOption.textContent || matchedOption.value;
    }
  }
  const builtinOption = optionFor("build");
  if (resolvedValue === "build" && builtinOption) {
    resolvedLabel = builtinOption.textContent || resolvedLabel;
  }
  select.value = resolvedValue;
  if (select.dataset) select.dataset.defaultAgentLabel = resolvedLabel;
  updateDrawerPinnedAgentHint({ isNewCard: true, defaultLabel: resolvedLabel });
}

async function loadAgentsForDrawer(card) {
  const select = $("drawer-pinned-agent");
  select.innerHTML = "";
  const empty = document.createElement("option");
  empty.value = "";
  empty.textContent = "(no pinned agent)";
  select.appendChild(empty);
  const builtin = document.createElement("option");
  builtin.value = "build";
  builtin.textContent = "build (built-in default)";
  select.appendChild(builtin);
  let agents = [];
  // In the All-projects view the card may belong to another project than
  // the currently selected one; its pinned-agent list comes from its own
  // project (cards carry project_id).
  const drawerProjectId =
    (card && card.project_id) ||
    (pendingCreateFromSession && pendingCreateFromSession.project_id) ||
    currentProjectId;
  if (!drawerProjectId) {
    if (card && card.pinned_agent_id) select.value = card.pinned_agent_id;
    return agents;
  }
  try {
    const data = await fetchJson(`/api/projects/${drawerProjectId}/agents`);
    agents = asArray(data, ["agents"]);
    for (const agent of agents) {
      if (!agent) continue;
      const value = agent.id != null ? String(agent.id) : "";
      if (!value) continue;
      const slug = agent.slug || agent.name || value;
      if (value === "build" || slug === "build") continue;
      const opt = document.createElement("option");
      opt.value = value;
      const modelLabel =
        agent.provider_id || agent.model_id
          ? formatProviderModel(agent.provider_id, agent.model_id, agent.variant)
          : "default model";
      opt.textContent = slug + " — " + modelLabel;
      select.appendChild(opt);
    }
  } catch (e) {
    setMessage("Failed to load agents: " + e.message);
  }
  if (card && card.pinned_agent_id) select.value = card.pinned_agent_id;
  return agents;
}

function setMetaRow(rowId, valueId, value, present) {
  const row = $(rowId);
  const valueEl = $(valueId);
  const has = present && value !== null && value !== undefined && String(value) !== "";
  row.hidden = !has;
  valueEl.textContent = has ? String(value) : "";
}

async function openDrawer(card) {
  stopLandingPoll();
  cancelCreateTaskFromSession();
  pendingCreateFromSession = null;
  if ($("card-drawer").hidden) cardDrawerReturnFocusEl = document.activeElement;
  currentCard = card;
  currentCardKind = cardKindOf(card);
  const headingEl = $("drawer-heading");
  if (headingEl)
    headingEl.textContent = card.ticket_key ? "Card " + card.ticket_key : "Card";
  const saveBtnEl = $("drawer-save-btn");
  if (saveBtnEl) saveBtnEl.textContent = "Save";
  const deleteBtnEl = $("drawer-delete-btn");
  if (deleteBtnEl) deleteBtnEl.hidden = false;
  const commentsSectionEl = $("drawer-comments");
  if (commentsSectionEl) commentsSectionEl.hidden = false;
  const attachmentsSectionEl = $("drawer-attachments");
  if (attachmentsSectionEl) attachmentsSectionEl.hidden = false;
  const linksSectionEl = $("drawer-links");
  if (linksSectionEl) linksSectionEl.hidden = false;
  const viewSessionBtnEl = $("drawer-view-session-btn");
  if (viewSessionBtnEl) viewSessionBtnEl.hidden = false;
  const viewDiffBtnEl = $("drawer-view-diff-btn");
  if (viewDiffBtnEl) viewDiffBtnEl.hidden = false;
  $("drawer-title").value = card.title || "";
  $("drawer-description").value = card.description || "";
  setDescriptionEditorMode("preview");
  const priorityEl = $("drawer-priority");
  if (card.priority) {
    if (!Array.from(priorityEl.options).some((o) => o.value === card.priority)) {
      const opt = document.createElement("option");
      opt.value = card.priority;
      opt.textContent = card.priority;
      priorityEl.appendChild(opt);
    }
    priorityEl.value = card.priority;
  }
  $("drawer-labels").value = labelsToText(card.labels);
  const drawerAgents = await loadAgentsForDrawer(card);
  updateDrawerPinnedAgentHint({ isNewCard: false });
  await loadDrawerModelOptions(card);
  const assignedAgent =
    (drawerAgents || []).find((a) => a.id === card.agent_id) || null;
  const pinnedAgent =
    (drawerAgents || []).find((a) => a.id === card.pinned_agent_id) || null;
  const agentForMeta = assignedAgent || pinnedAgent;
  const slug =
    card.agent_slug ||
    (agentForMeta && (agentForMeta.slug || agentForMeta.name)) ||
    null;
  const ticketModel = cardTicketModel(card);
  const provider =
    ticketModel.provider_id ||
    card.effective_provider_id ||
    card.agent_provider_id ||
    (agentForMeta && agentForMeta.provider_id) ||
    null;
  const modelText = ticketModel.model_id
    ? formatProviderModel(ticketModel.provider_id || null, ticketModel.model_id, ticketModel.variant || null)
    : card.effective_model_id
      ? formatProviderModel(card.effective_provider_id, card.effective_model_id, card.effective_variant)
      : card.agent_model_id
        ? formatProviderModel(card.agent_provider_id, card.agent_model_id, card.agent_variant)
        : agentForMeta && agentForMeta.model_id
          ? formatProviderModel(agentForMeta.provider_id, agentForMeta.model_id, agentForMeta.variant)
          : "default model";
  const hasAgent = !!(slug || card.agent_id || card.pinned_agent_id || provider || card.agent_model_id || ticketModel.model_id);

  const infoBlock = $("drawer-agent-model-info");
  if (infoBlock) {
    infoBlock.hidden = !hasAgent;
    if (hasAgent) {
      const agentEl = $("drawer-agent-info-agent");
      if (agentEl) {
        agentEl.textContent = "Agent: " + (slug || card.agent_id || card.pinned_agent_id || "—");
      }
      const providerEl = $("drawer-agent-info-provider");
      if (providerEl) providerEl.textContent = "Provider: " + (provider || "—");
      const modelEl = $("drawer-agent-info-model");
      if (modelEl) modelEl.textContent = "Model: " + modelText;
    }
  }

  setMetaRow("drawer-session-row", "drawer-session-id", card.session_id, !!card.session_id);
  const sourceSessionId = card.source_session_id || card.sourceSessionId || "";
  setMetaRow(
    "drawer-source-session-row",
    "drawer-source-session-id",
    sourceSessionId,
    !!sourceSessionId
  );
  const sourceBanner = $("drawer-source-session-banner");
  if (sourceBanner) {
    sourceBanner.hidden = !sourceSessionId;
    sourceBanner.textContent = sourceSessionId
      ? "Created from session " + sourceSessionId + " (source session linked)."
      : "";
  }
  setMetaRow("drawer-agent-row", "drawer-agent-id", slug || card.agent_id, !!(slug || card.agent_id));
  setMetaRow("drawer-provider-row", "drawer-agent-provider", provider || "—", hasAgent);
  setMetaRow("drawer-model-row", "drawer-agent-model", modelText, hasAgent);
  setMetaRow("drawer-attempts-row", "drawer-attempts", card.attempts, card.attempts !== null && card.attempts !== undefined);
  setMetaRow("drawer-error-row", "drawer-last-error", card.last_error, !!card.last_error);
  setMetaRow("drawer-warning-row", "drawer-warning", card.warning, !!card.warning);
  setMetaRow(
    "drawer-permission-row",
    "drawer-permission",
    card.permission_pending
      ? "Waiting for permission" +
          (card.permission_request_id ? " (" + card.permission_request_id + ")" : "")
      : "",
    !!card.permission_pending
  );

  const createTaskBtn = $("session-viewer-create-task-btn");
  if (createTaskBtn) createTaskBtn.hidden = !card.session_id;

  // Pending-acceptance surfacing: a Ready card dispatched with a session
  // that was never seen active. Show agent/model/attempt/since-when, warn
  // past the acceptance grace (default ACCEPTANCE_GRACE_SECS=60), and offer
  // Restart (retry) + Interrupt so it is recoverable from the drawer.
  const pendingAcceptance =
    card.pending_acceptance === true ||
    (currentCardKind === "ready" &&
      !!card.session_id &&
      !card.session_seen_active &&
      card.dispatched_at);
  const pendingEl = $("drawer-pending-acceptance");
  if (pendingEl) {
    pendingEl.hidden = !pendingAcceptance;
    pendingEl.classList.remove("is-overdue");
    if (pendingAcceptance) {
      const sinceMs = card.dispatched_at
        ? Date.parse(card.dispatched_at)
        : NaN;
      const overdue =
        !Number.isNaN(sinceMs) && Date.now() - sinceMs > 60 * 1000;
      if (overdue) pendingEl.classList.add("is-overdue");
      const bits = [
        "Pending acceptance: dispatched but the session has not started yet.",
        "Agent: " + (slug || card.agent_id || card.pinned_agent_id || "—"),
        "Model: " + modelText,
        "Attempt: " +
          (card.attempts !== null && card.attempts !== undefined
            ? card.attempts
            : "—"),
        "Session: " + (card.session_id || "—"),
        "Since: " + (card.dispatched_at || "—"),
      ];
      if (overdue) {
        bits.push(
          "Warning: this exceeds the acceptance grace period — the session may be dead. Use Restart or Interrupt to recover."
        );
      }
      pendingEl.textContent = bits.join(" ");
    } else {
      pendingEl.textContent = "";
    }
  }

  // Conditional action buttons based on the card's list kind.
  $("drawer-approve-btn").hidden = currentCardKind !== "review";
  $("drawer-request-changes-btn").hidden = currentCardKind !== "review";
  // "Include unsent comments" only applies to Request changes.
  const includeCommentsLabel = $("drawer-include-comments")
    ? $("drawer-include-comments").closest("label")
    : null;
  if (includeCommentsLabel) includeCommentsLabel.hidden = currentCardKind !== "review";
  const retryBtnEl = $("drawer-retry-btn");
  retryBtnEl.hidden = !(
    currentCardKind === "blocked" || pendingAcceptance
  );
  retryBtnEl.textContent = pendingAcceptance ? "Restart" : "Retry";
  $("drawer-interrupt-btn").hidden = !(
    currentCardKind === "in_progress" || pendingAcceptance
  );

  const sessionMessagesEl = $("session-messages");
  if (sessionMessagesEl) sessionMessagesEl.textContent = "";
  $("session-diff").textContent = "";
  $("drawer-output").textContent = "";
  $("card-drawer").hidden = false;
  const drawerBackdrop = $("card-drawer-backdrop");
  if (drawerBackdrop) drawerBackdrop.hidden = false;
  setCardDrawerBackgroundInert(true);
  document.body.classList.add("drawer-modal-open");
  const drawerFocusEl = $("drawer-close-btn");
  if (drawerFocusEl) drawerFocusEl.focus();
  updateDrawerLandingRow(card);
  updateDrawerLandingPreview(card);
  if (card.landing_status === "landing") {
    pollLanding(card.id);
  }
  await loadComments(card);
  await loadAttachments(card);
  await loadCardLinks(card);
}

// ---------------------------------------------------------------------------
// Card attachments (rich image uploads)
//
// Images are uploaded as base64 JSON (the server sniffs the magic bytes and
// caps them at 10 MiB) and rendered from the download endpoint. Filenames
// and uploader names are only ever set via textContent — never innerHTML —
// so a hostile filename cannot inject markup into the drawer.
const ATTACHMENT_MAX_BYTES = 10 * 1024 * 1024;
const ATTACHMENT_ACCEPTED_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];
const ATTACHMENT_TYPE_BY_EXT = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
};

function attachmentUrl(cardId, attachmentId) {
  return (
    "/api/cards/" +
    encodeURIComponent(cardId) +
    "/attachments/" +
    encodeURIComponent(attachmentId)
  );
}

function formatAttachmentBytes(n) {
  const size = Number(n) || 0;
  if (size < 1024) return size + " B";
  if (size < 1024 * 1024) return (size / 1024).toFixed(1) + " KB";
  return (size / (1024 * 1024)).toFixed(1) + " MB";
}

function attachmentContentType(file) {
  if (file && file.type) return file.type;
  const name = String((file && file.name) || "");
  const ext = name.slice(name.lastIndexOf(".") + 1).toLowerCase();
  return ATTACHMENT_TYPE_BY_EXT[ext] || "";
}

async function fileToBase64(file) {
  const buffer = await file.arrayBuffer();
  const bytes = new Uint8Array(buffer);
  let binary = "";
  const chunkSize = 0x8000;
  for (let i = 0; i < bytes.length; i += chunkSize) {
    binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunkSize));
  }
  return btoa(binary);
}

async function uploadAttachmentFile(card, file) {
  const contentType = attachmentContentType(file);
  if (!ATTACHMENT_ACCEPTED_TYPES.includes(contentType)) {
    throw new Error(
      "unsupported image type for " + (file.name || "file") + " (PNG, JPEG, GIF or WebP only)"
    );
  }
  if (file.size > ATTACHMENT_MAX_BYTES) {
    throw new Error(
      (file.name || "file") + " is " + formatAttachmentBytes(file.size) + " (max 10 MiB)"
    );
  }
  const dataBase64 = await fileToBase64(file);
  return fetchJson(
    `/api/cards/${card.id}/attachments`,
    jsonOptions("POST", {
      filename: file.name || "image.png",
      content_type: contentType,
      data_base64: dataBase64,
    })
  );
}

async function uploadAttachmentFiles(card, files) {
  const list = Array.from(files || []).filter(
    (f) =>
      f &&
      ((f.type || "").startsWith("image/") ||
        ATTACHMENT_ACCEPTED_TYPES.includes(attachmentContentType(f)))
  );
  if (!card || list.length === 0) return;
  let lastError = null;
  for (const file of list) {
    try {
      await uploadAttachmentFile(card, file);
    } catch (e) {
      lastError = e;
    }
  }
  await loadAttachments(card);
  await loadBoard(currentProjectId);
  if (lastError) {
    setMessage("Failed to upload image: " + lastError.message);
  } else {
    setMessage("Image attached to card.");
  }
}

function renderAttachments(card, attachments) {
  const listEl = $("drawer-attachments-list");
  if (!listEl) return;
  listEl.innerHTML = "";
  if (!attachments || attachments.length === 0) {
    const empty = document.createElement("p");
    empty.className = "attachment-empty muted";
    empty.textContent = "No attachments yet.";
    listEl.appendChild(empty);
    return;
  }
  for (const attachment of attachments) {
    const item = document.createElement("div");
    item.className = "attachment-item";
    const url = attachment.url || attachmentUrl(card.id, attachment.id);

    const link = document.createElement("a");
    link.className = "attachment-link";
    link.href = url;
    link.target = "_blank";
    link.rel = "noopener";
    if (String(attachment.content_type || "").startsWith("image/")) {
      const img = document.createElement("img");
      img.className = "attachment-thumb attachment-image";
      img.src = url;
      img.alt = attachment.filename || "attachment";
      img.loading = "lazy";
      link.appendChild(img);
    } else {
      const fallback = document.createElement("span");
      fallback.className = "attachment-thumb-fallback";
      fallback.textContent = "🖼";
      link.appendChild(fallback);
    }
    item.appendChild(link);

    const meta = document.createElement("div");
    meta.className = "attachment-meta";
    const name = document.createElement("div");
    name.className = "attachment-filename";
    name.textContent = attachment.filename || "(unnamed)";
    meta.appendChild(name);
    const detail = document.createElement("div");
    detail.className = "attachment-detail muted";
    detail.textContent =
      (attachment.content_type || "") +
      " · " +
      formatAttachmentBytes(attachment.size_bytes) +
      " · " +
      (attachment.uploader_name || "unknown") +
      (attachment.created_at ? " · " + attachment.created_at : "") +
      (attachment.sent_to_agent ? " · sent to agent" : " · not yet sent to agent");
    meta.appendChild(detail);
    item.appendChild(meta);

    const actions = document.createElement("div");
    actions.className = "attachment-actions";
    const download = document.createElement("a");
    download.className = "attachment-download";
    download.href = url;
    download.download = attachment.filename || "";
    download.textContent = "Download";
    actions.appendChild(download);
    const delBtn = document.createElement("button");
    delBtn.type = "button";
    delBtn.className = "attachment-delete-btn";
    delBtn.textContent = "Delete";
    delBtn.addEventListener("click", async () => {
      try {
        await fetchJson(attachmentUrl(card.id, attachment.id), { method: "DELETE" });
        await loadAttachments(card);
        await loadBoard(currentProjectId);
      } catch (e) {
        setMessage("Failed to delete attachment: " + e.message);
      }
    });
    actions.appendChild(delBtn);
    item.appendChild(actions);

    listEl.appendChild(item);
  }
}

async function loadAttachments(card) {
  const listEl = $("drawer-attachments-list");
  if (!listEl || !card) return;
  let attachments = [];
  try {
    const data = await fetchJson(`/api/cards/${card.id}/attachments`);
    attachments = asArray(data, ["attachments"]);
  } catch (e) {
    setMessage("Failed to load attachments: " + e.message);
    return;
  }
  renderAttachments(card, attachments);
}

async function loadComments(card) {
  const listEl = $("drawer-comments-list");
  if (!listEl || !card) return;
  listEl.innerHTML = "";
  let comments = [];
  try {
    const data = await fetchJson(`/api/cards/${card.id}/comments`);
    comments = asArray(data, ["comments"]);
  } catch (e) {
    setMessage("Failed to load comments: " + e.message);
    return;
  }
  if (comments.length === 0) {
    listEl.innerHTML = "<p>No comments yet.</p>";
    fadeInNewChatMessages(listEl, ".comment-bubble");
    return;
  }
  for (const comment of comments) {
    const item = document.createElement("div");
    const isOwnComment = !!(comment.author_id && currentUser && comment.author_id === currentUser.id);
    const isOutcomeComment = !isOwnComment && comment.author_name === "Coordinator";
    item.className =
      "drawer-comment comment-bubble" +
      (isOwnComment ? " comment-bubble-own" : "") +
      (isOutcomeComment ? " comment-bubble-outcome outcome" : "");

    const meta = document.createElement("div");
    meta.className = "drawer-comment-meta";
    meta.textContent = (comment.author_name || "") + " · " + (comment.created_at || "");
    item.appendChild(meta);

    const body = document.createElement("div");
    body.className = "drawer-comment-body markdown-lite";
    body.innerHTML = markdownLite(comment.body || "");
    item.appendChild(body);

    const actions = document.createElement("div");
    actions.className = "drawer-comment-actions comment-bubble-actions";

    if (comment.sent_to_agent) {
      const badge = document.createElement("span");
      badge.className = "sent-badge";
      badge.textContent = "sent to agent";
      actions.appendChild(badge);
    }

    const canDelete = currentUser && (comment.author_id === currentUser.id || currentUser.is_admin);
    if (canDelete) {
      const delBtn = document.createElement("button");
      delBtn.type = "button";
      delBtn.textContent = "Delete";
      delBtn.addEventListener("click", async () => {
        try {
          await fetchJson(`/api/cards/${card.id}/comments/${comment.id}`, { method: "DELETE" });
          await loadComments(card);
        } catch (e) {
          setMessage("Failed to delete comment: " + e.message);
        }
      });
      actions.appendChild(delBtn);
    }

    if (card.session_id && !comment.sent_to_agent) {
      const sendBtn = document.createElement("button");
      sendBtn.type = "button";
      sendBtn.textContent = "Send to agent";
      sendBtn.addEventListener("click", async () => {
        try {
          await fetchJson(`/api/cards/${card.id}/comments/${comment.id}/send-to-agent`, jsonOptions("POST", {}));
          await loadComments(card);
          await loadBoard(currentProjectId);
        } catch (e) {
          setMessage("Failed to send comment to agent: " + e.message);
        }
      });
      actions.appendChild(sendBtn);
    }

    if (actions.childNodes.length > 0) {
      item.appendChild(actions);
    }

    listEl.appendChild(item);
  }
  fadeInNewChatMessages(listEl, ".comment-bubble");
}

// BEGIN card-links
// Typed links between cards: pure helpers plus drawer rendering. All link
// text is assigned via textContent (never raw innerHTML) so a hostile relation
// or title cannot inject markup into the drawer.
function cardLinksOf(card) {
  if (!card || !Array.isArray(card.links)) return [];
  return card.links;
}

function cardLinkBadgeText(card) {
  const links = cardLinksOf(card);
  if (links.length === 0) return "";
  return "🔗 " + links.length;
}

function cardLinkStatusText(link) {
  if (!link) return "";
  if (link.missing) return "missing";
  return link.status || link.list_kind || "";
}

function renderCardLinks(card, links) {
  const listEl = $("drawer-links-list");
  if (!listEl) return;
  const entries = Array.isArray(links) ? links : cardLinksOf(card);
  listEl.innerHTML = "";
  if (entries.length === 0) {
    const empty = document.createElement("p");
    empty.className = "muted";
    empty.textContent = "No links yet.";
    listEl.appendChild(empty);
    return;
  }
  for (const link of entries) {
    const safeLink = link || {};
    const item = document.createElement("div");
    item.className = "drawer-link-item";
    const relation = document.createElement("span");
    relation.className = "drawer-link-relation";
    relation.textContent = String(safeLink.relation || "");
    item.appendChild(relation);
    const direction = document.createElement("span");
    direction.className = "drawer-link-direction muted";
    direction.textContent = String(safeLink.direction || "");
    item.appendChild(direction);
    if (safeLink.missing) {
      const missing = document.createElement("span");
      missing.className = "drawer-link-missing";
      missing.textContent = "missing";
      item.appendChild(missing);
    } else {
      const openBtn = document.createElement("button");
      openBtn.type = "button";
      openBtn.className = "drawer-link-open";
      const keyText = safeLink.ticket_key ? String(safeLink.ticket_key) : "";
      const titleText = safeLink.title ? String(safeLink.title) : "";
      openBtn.textContent =
        [keyText, titleText].filter(Boolean).join(" ") ||
        String(safeLink.card_id || "") ||
        "Open";
      openBtn.addEventListener("click", (event) => {
        if (event && event.stopPropagation) event.stopPropagation();
        const targetCard = findCardById(safeLink.card_id);
        if (targetCard) openDrawer(targetCard);
      });
      item.appendChild(openBtn);
      const status = document.createElement("span");
      status.className = "drawer-link-status muted";
      status.textContent = cardLinkStatusText(safeLink);
      item.appendChild(status);
    }
    const removeBtn = document.createElement("button");
    removeBtn.type = "button";
    removeBtn.className = "drawer-link-remove";
    removeBtn.textContent = "Remove";
    removeBtn.addEventListener("click", async (event) => {
      if (event && event.stopPropagation) event.stopPropagation();
      const ownerCard = card && card.id ? card : currentCard;
      if (!ownerCard || !ownerCard.id) return;
      try {
        await fetchJson(
          `/api/cards/${ownerCard.id}/links/${encodeURIComponent(safeLink.id)}`,
          { method: "DELETE" }
        );
        await loadCardLinks(ownerCard);
        await loadBoard(currentProjectId);
      } catch (e) {
        const errorEl = $("drawer-link-error");
        if (errorEl) {
          errorEl.textContent = "Failed to remove link: " + e.message;
          errorEl.hidden = false;
        }
        setMessage("Failed to remove link: " + e.message);
      }
    });
    item.appendChild(removeBtn);
    listEl.appendChild(item);
  }
}

async function loadCardLinks(card) {
  const listEl = $("drawer-links-list");
  if (!listEl || !card) return;
  const errorEl = $("drawer-link-error");
  if (errorEl) {
    errorEl.textContent = "";
    errorEl.hidden = true;
  }
  let links = [];
  try {
    const data = await fetchJson(`/api/cards/${card.id}/links`);
    links = asArray(data, ["links"]);
  } catch (e) {
    if (errorEl) {
      errorEl.textContent = "Failed to load links: " + e.message;
      errorEl.hidden = false;
    }
    setMessage("Failed to load links: " + e.message);
    renderCardLinks(card, []);
    return;
  }
  renderCardLinks(card, links);
}
// END card-links

function closeDrawer() {
  stopLandingPoll();
  const landingRow = $("drawer-landing-row");
  if (landingRow) landingRow.hidden = true;
  const landingText = $("drawer-landing-text");
  if (landingText) landingText.textContent = "";
  const previewRow = $("drawer-landing-preview-row");
  if (previewRow) previewRow.hidden = true;
  const previewText = $("drawer-landing-preview-text");
  if (previewText) previewText.textContent = "";
  const reviewRow = $("drawer-review-row");
  if (reviewRow) reviewRow.hidden = true;
  const reviewText = $("drawer-review-text");
  if (reviewText) reviewText.textContent = "";
  const landingChoice = $("drawer-landing-choice");
  if (landingChoice) landingChoice.hidden = true;
  // Closing the drawer cancels any in-flight "create task from session"
  // generation so a late result can never reopen the form unexpectedly.
  cancelCreateTaskFromSession();
  pendingCreateFromSession = null;
  $("card-drawer").hidden = true;
  const drawerBackdrop = $("card-drawer-backdrop");
  if (drawerBackdrop) drawerBackdrop.hidden = true;
  setCardDrawerBackgroundInert(false);
  document.body.classList.remove("drawer-modal-open");
  if (cardDrawerReturnFocusEl && document.contains(cardDrawerReturnFocusEl)) {
    try { cardDrawerReturnFocusEl.focus(); } catch (e) { /* ignore */ }
  }
  cardDrawerReturnFocusEl = null;
  currentCard = null;
  currentCardKind = null;
  const headingEl = $("drawer-heading");
  if (headingEl) headingEl.textContent = "Card";
  const sourceBanner = $("drawer-source-session-banner");
  if (sourceBanner) {
    sourceBanner.hidden = true;
    sourceBanner.textContent = "";
  }
  const attachmentsListEl = $("drawer-attachments-list");
  if (attachmentsListEl) attachmentsListEl.innerHTML = "";
  const attachmentFileEl = $("drawer-attachment-file");
  if (attachmentFileEl) attachmentFileEl.value = "";
}

function renderIntoPre(preId, data) {
  const el = $(preId);
  const text = typeof data === "string" ? data : JSON.stringify(data, null, 2);
  el.textContent = text;
  $("drawer-output").textContent = text;
  return el;
}

// ---------------------------------------------------------------- session viewer

// Conversation kind shared by rendering and optimistic reconciliation.
// Stored coordinator messages (role "coordinator", body + parts) count as
// assistant items; terminal "idle" markers are session plumbing.
function sessionMessageKind(msg) {
  const rawKind = String((msg && (msg.type || msg.role)) || "").toLowerCase();
  return rawKind === "coordinator" ? "assistant" : rawKind;
}

function sessionTextOf(msg) {
  if (!msg) return "";
  if (typeof msg === "string") return msg;
  if (typeof msg.text === "string" && msg.text) return msg.text;
  const textParts = Array.isArray(msg.content) ? msg.content
    : Array.isArray(msg.parts) ? msg.parts : null;
  if (textParts) {
    const parts = [];
    for (const part of textParts) {
      if (typeof part === "string") parts.push(part);
      else if (part && typeof part.text === "string") parts.push(part.text);
      else if (part && typeof part.content === "string") parts.push(part.content);
    }
    if (parts.join("")) return parts.join("\n");
  }
  if (typeof msg.content === "string") return msg.content;
  if (typeof msg.body === "string") return msg.body;
  if (typeof msg.text === "string") return msg.text;
  return "";
}

// Board coordinator prompts sent upstream prepend board-added context
// (delta/snapshot/system note/full priming prompt) before a trailing
// `\nUser message: ` marker. Split that back apart for display so the user
// bubble shows only what the human wrote while the injected context renders
// as a separate system note. Ordinary messages are returned unchanged.
const COORDINATOR_USER_MESSAGE_MARKER = "\nUser message: ";
const COORDINATOR_CONTEXT_PREFIX_RE =
  /^(?:You are the board coordinator|Board changes since your last turn|Board snapshot\b|Transcript divergence detected|Context note: this coordinator session|Board CLI token update:|System note:)/;

// After upstream compaction/reset the coordinator is re-primed upstream
// with the full instructions block, but those instructions are internal
// priming and must not be shown again as a visible system-context note.
// Strip the leading instructions only on a re-prime context (one carrying
// the re-prime context note); first-prime prompts keep them visible.
function stripCoordinatorReprimeInstructions(context) {
  const text = String(context == null ? "" : context);
  if (!text.startsWith("You are the board coordinator")) return text;
  if (!text.includes("Context note: this coordinator session was re-primed")) return text;
  const projectAt = text.indexOf("\nProject: ");
  if (projectAt >= 0) return text.slice(projectAt + 1);
  const tailAt = text.indexOf("Valid list_kind values");
  if (tailAt >= 0) {
    const lineEnd = text.indexOf("\n", tailAt);
    if (lineEnd >= 0) return text.slice(lineEnd + 1).replace(/^\s+/, "");
  }
  return "";
}

function parseCoordinatorUserPrompt(raw) {
  const text = String(raw == null ? "" : raw);
  const markerAt = text.indexOf(COORDINATOR_USER_MESSAGE_MARKER);
  if (markerAt < 0) return { userText: text, systemContext: "" };
  const prefix = text.slice(0, markerAt).trim();
  const hasBoardPrefix =
    !prefix || COORDINATOR_CONTEXT_PREFIX_RE.test(prefix);
  if (!hasBoardPrefix) return { userText: text, systemContext: "" };
  return {
    userText: text.slice(markerAt + COORDINATOR_USER_MESSAGE_MARKER.length),
    systemContext: stripCoordinatorReprimeInstructions(prefix),
  };
}

function systemContextNoteHtml(context) {
  const text = stripCoordinatorReprimeInstructions(
    String(context == null ? "" : context).trim()
  ).trim();
  if (!text) return "";
  return (
    '<div class="sv-system-context" role="note">' +
    '<div class="sv-system-context-label">System added board context</div>' +
    '<div class="sv-system-context-body">' + escapeHtml(text) + "</div></div>"
  );
}

// ---------------------------------------------------------------------------
// Markdown checklists in card descriptions: "- [ ]" / "- [x]" task lists.
//
// The rendered preview (see renderDescriptionPreview) is built with the
// same markdownLite() used by the session viewer; markdownLite escapes
// HTML first (escapeHtml) before any markup is produced. Checklist lines
// become clickable checkboxes whose indices match the raw Markdown lines
// (ignoring fenced code blocks), so toggling one can be persisted back
// into the saved Markdown description.

const CHECKLIST_LINE_RE = /^([ \t]*)([-*+])[ \t]+\[([ xX])\][ \t]?([^\n]*)$/;

function parseChecklistLine(line) {
  const match = CHECKLIST_LINE_RE.exec(line == null ? "" : String(line));
  if (!match) return null;
  return {
    indent: match[1] || "",
    bullet: match[2] || "-",
    checked: match[3] === "x" || match[3] === "X",
    text: (match[4] || "").trim(),
  };
}

function isFenceLine(line) {
  const trimmed = String(line || "").replace(/^\s+/, "");
  return trimmed.startsWith("```") || trimmed.startsWith("~~~");
}

// All "- [ ]" / "- [x]" items in a Markdown description, in order,
// ignoring items inside fenced code blocks.
function checklistItems(markdown) {
  const items = [];
  let inFence = false;
  for (const rawLine of String(markdown == null ? "" : markdown).split("\n")) {
    const line = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;
    if (isFenceLine(line)) {
      inFence = !inFence;
      continue;
    }
    if (inFence) continue;
    const parsed = parseChecklistLine(line);
    if (parsed) {
      items.push({ index: items.length, checked: parsed.checked, text: parsed.text });
    }
  }
  return items;
}

// {done, total} progress for a raw Markdown description string.
function checklistProgress(markdown) {
  const items = checklistItems(markdown);
  let done = 0;
  for (const item of items) {
    if (item.checked) done += 1;
  }
  return { done: done, total: items.length };
}

// Progress for a card object: prefer the server-computed fields
// (checklist_done/checklist_total, or checklist/checklist_progress
// objects), falling back to parsing the description locally.
function cardChecklistProgress(card) {
  if (!card) return { done: 0, total: 0 };
  if (typeof card.checklist_done === "number" && typeof card.checklist_total === "number") {
    return { done: card.checklist_done, total: card.checklist_total };
  }
  const nested = card.checklist || card.checklist_progress || null;
  if (nested && typeof nested.done === "number" && typeof nested.total === "number") {
    return { done: nested.done, total: nested.total };
  }
  return checklistProgress(card.description || "");
}

function formatChecklistProgress(progress) {
  if (!progress || !progress.total) return "";
  return progress.done + "/" + progress.total;
}

// Return `markdown` with the index-th checklist item (0-based, fenced
// code ignored) set to `checked` ("- [x]" when true, "- [ ]" when false),
// preserving every other line byte-for-byte. Null when out of range.
function setChecklistItemChecked(markdown, index, checked) {
  const lines = String(markdown == null ? "" : markdown).split("\n");
  let inFence = false;
  let current = -1;
  for (let i = 0; i < lines.length; i++) {
    const rawLine = lines[i];
    const cr = rawLine.endsWith("\r") ? "\r" : "";
    const line = cr ? rawLine.slice(0, -1) : rawLine;
    if (isFenceLine(line)) {
      inFence = !inFence;
      continue;
    }
    if (inFence) continue;
    const parsed = parseChecklistLine(line);
    if (!parsed) continue;
    current += 1;
    if (current !== index) continue;
    const bracketAt = line.indexOf("[");
    if (bracketAt < 0) return null;
    lines[i] =
      line.slice(0, bracketAt) +
      "[" + (checked ? "x" : " ") + "]" +
      line.slice(bracketAt + 3) +
      cr;
    return lines.join("\n");
  }
  return null;
}

function toggleChecklistItemInMarkdown(markdown, index) {
  const items = checklistItems(markdown);
  const item = items[index];
  if (!item) return null;
  return setChecklistItemChecked(markdown, index, !item.checked);
}

// chat-pure:markdown:start
function markdownLiteSafeUrl(url) {
  const u = String(url == null ? "" : url).trim().replace(/&amp;/g, "&");
  if (!u) return null;
  if (/^(https?:\/\/|mailto:)/i.test(u)) return u;
  if (u.startsWith("#") || u.startsWith("/")) return u;
  return null;
}

// Lightweight syntax highlighting for fenced code. Rules are sticky regexes
// applied left to right exactly once per character, so highlighting is
// linear in the code length, and every token is escaped before it becomes
// markup. Unknown languages render as plain escaped code.
const CODE_KEYWORDS = {
  js: "async await break case catch class const continue debugger default delete do else export extends finally for from function if import in instanceof let new of return static super switch this throw try typeof var void while yield",
  ts: "abstract any as async await boolean break case catch class const continue declare default delete do else enum export extends finally for from function if implements import in instanceof interface let namespace new number of private protected public readonly return static string super switch this throw try type typeof var void while yield",
  rust: "as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while",
  python: "and as assert async await break class continue def del elif else except False finally for from global if import in is lambda None nonlocal not or pass raise return True try while with yield",
  go: "break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var",
  bash: "if then else elif fi for while do done case esac function in return local export echo cd",
  sh: "if then else elif fi for while do done case esac function in return local export echo cd",
  sql: "select from where insert into values update set delete create table drop alter add index join left right inner outer on group by order having limit offset as and or not null is distinct union all",
};

const CODE_GRAMMAR_CACHE = new Map();

function codeWordPattern(words) {
  return String(words || "").trim().split(/\s+/).filter(Boolean).join("|");
}

function codeStickyRule(pattern, cls) {
  return { re: new RegExp(pattern, "y"), cls };
}

function codeGrammar(lang) {
  const language = String(lang || "").toLowerCase();
  if (CODE_GRAMMAR_CACHE.has(language)) return CODE_GRAMMAR_CACHE.get(language);
  const rules = [];
  const words = CODE_KEYWORDS[language] || "";
  const hashComments = ["python", "bash", "sh", "yaml", "yml", "toml", "ruby"].includes(language);
  const markup = ["html", "xml", "svg", "vue"].includes(language);
  if (markup) {
    rules.push(codeStickyRule("<!--[\\s\\S]*?-->", "tok-comment"));
    rules.push(codeStickyRule("</?[a-zA-Z][a-zA-Z0-9-]*", "tok-tag"));
    rules.push(codeStickyRule("\"(?:[^\"\\\\]|\\\\.)*\"", "tok-string"));
    rules.push(codeStickyRule("'(?:[^'\\\\]|\\\\.)*'", "tok-string"));
    rules.push(codeStickyRule("[a-zA-Z-]+(?=\\s*=)", "tok-attr"));
  } else {
    if (hashComments) rules.push(codeStickyRule("#[^\\n]*", "tok-comment"));
    else if (language === "sql") rules.push(codeStickyRule("--[^\\n]*", "tok-comment"));
    else if (language !== "json") {
      rules.push(codeStickyRule("//[^\\n]*", "tok-comment"));
      rules.push(codeStickyRule("/\\*[\\s\\S]*?\\*/", "tok-comment"));
    }
    if (language === "json") {
      rules.push(codeStickyRule("\"(?:[^\"\\\\]|\\\\.)*\"(?=\\s*:)", "tok-key"));
      rules.push(codeStickyRule("\\b(?:true|false|null)\\b", "tok-bool"));
    }
    rules.push(codeStickyRule("\"(?:[^\"\\\\\\n]|\\\\.)*\"", "tok-string"));
    rules.push(codeStickyRule("'(?:[^'\\\\\\n]|\\\\.)*'", "tok-string"));
    rules.push(codeStickyRule("`(?:[^`\\\\]|\\\\.)*`", "tok-string"));
    rules.push(codeStickyRule("\\b\\d+(?:\\.\\d+)?\\b", "tok-number"));
    if (words) rules.push(codeStickyRule("\\b(?:" + codeWordPattern(words) + ")\\b", "tok-keyword"));
  }
  CODE_GRAMMAR_CACHE.set(language, rules);
  return rules;
}

function highlightCode(code, lang) {
  const source = String(code == null ? "" : code);
  const rules = codeGrammar(lang);
  if (!rules.length) return escapeHtml(source);
  let out = "";
  let plain = "";
  let i = 0;
  while (i < source.length) {
    let matched = null;
    for (const rule of rules) {
      rule.re.lastIndex = i;
      const m = rule.re.exec(source);
      if (m && m.index === i && m[0].length > 0) { matched = { rule, text: m[0] }; break; }
    }
    if (matched) {
      if (plain) { out += escapeHtml(plain); plain = ""; }
      out += '<span class="' + matched.rule.cls + '">' + escapeHtml(matched.text) + "</span>";
      i += matched.text.length;
    } else {
      plain += source[i];
      i += 1;
    }
  }
  if (plain) out += escapeHtml(plain);
  return out;
}

// Trailing punctuation belongs to the sentence, not to a bare autolinked URL.
function markdownAutolinkUrl(raw) {
  let url = String(raw == null ? "" : raw);
  while (/[.,;:!?]$/.test(url)) url = url.slice(0, -1);
  while (
    url.endsWith(")") &&
    (url.match(/\)/g) || []).length > (url.match(/\(/g) || []).length
  ) {
    url = url.slice(0, -1);
  }
  return url;
}

// Inline formatting for already-escaped text. Code spans, links, images and
// autolinks are pulled out first as placeholders so later rules never rewrite
// their contents. URLs go through markdownLiteSafeUrl: only http(s)/mailto and
// relative #/ links become anchors; images additionally reject mailto. Bare
// http(s) URLs autolink, while anything else (javascript:, data:, …) stays
// literal text. Every attribute value is escaped.
function markdownInline(html) {
  const codeSpans = [];
  const protectedHtml = [];
  const protect = (markup) => {
    protectedHtml.push(markup);
    return "\u0002" + (protectedHtml.length - 1) + "\u0002";
  };
  let out = String(html == null ? "" : html).replace(/`([^`\n]+)`/g, (match, code) => {
    codeSpans.push(code);
    return "\u0001" + (codeSpans.length - 1) + "\u0001";
  });
  // Images before links: ![alt](url) contains [alt](url).
  out = out.replace(/!\[([^\]]*)\]\(([^)\s]+)\)/g, (match, alt, url) => {
    const safe = markdownLiteSafeUrl(url);
    if (!safe || /^mailto:/i.test(safe)) return match;
    return protect(
      '<img class="sv-md-image" src="' + escapeHtml(safe) + '" alt="' +
      escapeHtml(alt) + '" loading="lazy" referrerpolicy="no-referrer">'
    );
  });
  out = out.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (match, label, url) => {
    const safe = markdownLiteSafeUrl(url);
    if (!safe) return match;
    return protect(
      '<a class="sv-link" href="' + escapeHtml(safe) +
      '" target="_blank" rel="noopener noreferrer">' + label + "</a>"
    );
  });
  out = out.replace(/\bhttps?:\/\/[^\s<>"'\u0001\u0002]+/g, (match) => {
    const url = markdownAutolinkUrl(match);
    const safe = markdownLiteSafeUrl(url);
    if (!safe) return match;
    const trailing = match.slice(url.length);
    return protect(
      '<a class="sv-link sv-autolink" href="' + escapeHtml(safe) +
      '" target="_blank" rel="noopener noreferrer">' + escapeHtml(safe) + "</a>"
    ) + trailing;
  });
  out = out.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  out = out.replace(/(^|[^*])\*([^*\n]+)\*/g, "$1<em>$2</em>");
  out = out.replace(/~~([^~]+)~~/g, "<del>$1</del>");
  out = out.replace(/\u0001(\d+)\u0001/g, (match, index) => "<code>" + (codeSpans[Number(index)] || "") + "</code>");
  out = out.replace(/\u0002(\d+)\u0002/g, (match, index) => protectedHtml[Number(index)] || "");
  return out;
}

function markdownTableCells(line) {
  let text = String(line == null ? "" : line).trim();
  if (text.startsWith("|")) text = text.slice(1);
  if (text.endsWith("|")) text = text.slice(0, -1);
  return text.split("|").map((cell) => cell.trim());
}

function markdownTableAlign(cell) {
  const value = String(cell || "").trim();
  if (!/^:?-+:?$/.test(value)) return "";
  if (value.startsWith(":") && value.endsWith(":")) return "center";
  if (value.endsWith(":")) return "right";
  if (value.startsWith(":")) return "left";
  return "";
}

function markdownTableHtml(headerLine, alignLine, bodyLines) {
  const headers = markdownTableCells(headerLine);
  const aligns = markdownTableCells(alignLine).map(markdownTableAlign);
  const row = (cells, tag) =>
    "<tr>" +
    headers
      .map((_, index) => {
        const align = aligns[index] ? ' style="text-align:' + aligns[index] + '"' : "";
        return "<" + tag + align + ">" + markdownInline(cells[index] || "") + "</" + tag + ">";
      })
      .join("") +
    "</tr>";
  let html = '<div class="sv-table-wrap"><table class="sv-table"><thead>' + row(headers, "th") + "</thead><tbody>";
  for (const line of bodyLines) html += row(markdownTableCells(line), "td");
  return html + "</tbody></table></div>";
}

const MD_LARGE_CODE_CHARS = 4000;

function markdownCodeBlockHtml(lang, code) {
  const language = String(lang || "").trim().toLowerCase();
  const label = language || "text";
  const value = String(code == null ? "" : code);
  const body = '<pre class="sv-code"><code>' + highlightCode(value, language) + "</code></pre>";
  const large = value.length >= MD_LARGE_CODE_CHARS;
  return (
    '<div class="sv-code-block" data-lang="' + escapeHtml(language) + '">' +
    '<div class="sv-code-head"><span class="sv-code-lang">' + escapeHtml(label) + "</span>" +
    '<button type="button" class="sv-code-copy" aria-label="Copy code">Copy</button></div>' +
    (large
      ? '<details class="sv-code-details"><summary>' +
        value.split("\n").length + " lines · " + Math.round(value.length / 1024) +
        " KB · expand</summary>" + body + "</details>"
      : body) +
    "</div>"
  );
}

function markdownLite(text, options) {
  const opts = options || {};
  const source = String(text == null ? "" : text);
  const codeBlocks = [];
  // Pull fenced code out before anything else, so block/inline rules never
  // touch its contents (it is escaped by the code renderer instead).
  let html = source.replace(/```([a-zA-Z0-9_+-]*)[^\n]*\n?([\s\S]*?)```/g, (match, lang, code) => {
    codeBlocks.push({ lang: lang || "", code: code });
    return "\n\u0000CB" + (codeBlocks.length - 1) + "\u0000\n";
  });
  // Always escape HTML before producing markup; every rule below works on
  // the escaped text, so user-authored markup can never become live HTML.
  html = escapeHtml(html);

  const lines = html.split("\n");
  const out = [];
  let paragraph = [];
  let listTag = "";
  let listItems = [];
  let quote = [];
  let checklistIndex = 0;

  const flushParagraph = () => {
    if (!paragraph.length) return;
    out.push(paragraph.map(markdownInline).join("<br>"));
    paragraph = [];
  };
  const flushList = () => {
    if (!listItems.length) return;
    const tag = listTag || "ul";
    out.push(
      "<" + tag + ">" +
      listItems.map((item) => "<li>" + markdownInline(item) + "</li>").join("") +
      "</" + tag + ">"
    );
    listItems = [];
    listTag = "";
  };
  const flushQuote = () => {
    if (!quote.length) return;
    out.push("<blockquote>" + quote.map(markdownInline).join("<br>") + "</blockquote>");
    quote = [];
  };
  const flushAll = () => { flushParagraph(); flushList(); flushQuote(); };

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const trimmed = line.trim();
    if (!trimmed) { flushAll(); continue; }
    if (/^\u0000CB\d+\u0000$/.test(trimmed)) { flushAll(); out.push(trimmed); continue; }
    const heading = /^(#{1,6})\s+(.*)$/.exec(trimmed);
    if (heading) {
      flushAll();
      const level = heading[1].length;
      if (level <= 3) {
        out.push("<h4>" + markdownInline(heading[2]) + "</h4>");
      } else {
        out.push("<h" + level + ">" + markdownInline(heading[2]) + "</h" + level + ">");
      }
      continue;
    }
    if (/^(?:---|\*\*\*|___)$/.test(trimmed)) { flushAll(); out.push("<hr>"); continue; }
    // Task-list items before generic bullets. In the description preview
    // (opts.interactiveChecklist) these are clickable checkboxes carrying
    // data-checklist-index; elsewhere (session viewer) they render disabled.
    const checklist = /^([ \t]*)(?:[-*+])[ \t]+\[([ xX])\][ \t]?([^\n]*)$/.exec(line);
    if (checklist) {
      flushAll();
      const index = checklistIndex;
      checklistIndex += 1;
      const checked = checklist[2] === "x" || checklist[2] === "X";
      out.push(
        '<div class="task-list-item checklist-item' +
        (checked ? " is-done done" : "") +
        '" data-checklist-index="' + index + '" data-checked="' + checked + '">' +
        '<input type="checkbox" class="checklist-checkbox task-list-checkbox"' +
        ' data-checklist-index="' + index + '"' +
        (checked ? " checked" : "") +
        (opts.interactiveChecklist ? "" : " disabled") +
        "> " +
        '<span class="task-list-text">' + (checklist[3] || "") + "</span></div>"
      );
      continue;
    }
    if (
      trimmed.includes("|") && i + 1 < lines.length &&
      /^\s*\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*)+\|?\s*$/.test(lines[i + 1])
    ) {
      flushAll();
      const body = [];
      let j = i + 2;
      while (j < lines.length && lines[j].trim() && lines[j].includes("|")) {
        body.push(lines[j]);
        j += 1;
      }
      out.push(markdownTableHtml(line, lines[i + 1], body));
      i = j - 1;
      continue;
    }
    if (/^\s*&gt;\s?/.test(line)) {
      flushParagraph(); flushList();
      quote.push(line.replace(/^\s*&gt;\s?/, ""));
      continue;
    }
    const ordered = /^\s*\d+[.)]\s+(.*)$/.exec(line);
    const bullet = /^\s*[-*+]\s+(.*)$/.exec(line);
    if (ordered || bullet) {
      flushParagraph(); flushQuote();
      const tag = ordered ? "ol" : "ul";
      if (listTag && listTag !== tag) flushList();
      listTag = tag;
      listItems.push((ordered ? ordered[1] : bullet[1]) || "");
      continue;
    }
    flushList(); flushQuote();
    paragraph.push(line);
  }
  flushAll();

  return out.join("\n").replace(/\u0000CB(\d+)\u0000/g, (match, index) => {
    const block = codeBlocks[Number(index)] || { lang: "", code: "" };
    return markdownCodeBlockHtml(block.lang, block.code);
  });
}
// chat-pure:markdown:end

// BEGIN card-description-preview-pure
// Card faces show a short preview of the saved Markdown instead of the whole
// description. Short descriptions pass through unchanged; longer ones are cut
// to a clean ellipsis, never splitting a surrogate pair, and a code span or
// fenced code block cut by truncation is closed (best effort) so markdownLite
// still renders valid Markdown. Pure (no DOM) so it can run under node/gjs.
function cardDescriptionPreview(markdown) {
  const MAX_CHARS = 300;
  const ELLIPSIS = "\u2026";
  const source = String(markdown == null ? "" : markdown);
  if (source.length <= MAX_CHARS) return source;

  const countOccurrences = (text, needle) => {
    let total = 0;
    let from = 0;
    while (from < text.length) {
      const at = text.indexOf(needle, from);
      if (at === -1) break;
      total += 1;
      from = at + needle.length;
    }
    return total;
  };
  const sliceSafe = (length) => {
    let text = source.slice(0, Math.max(0, length));
    // Never split a surrogate pair (e.g. an emoji at the cut point).
    if (/[\uD800-\uDBFF]$/.test(text)) text = text.slice(0, -1);
    return text;
  };

  // Reserve room for a closing fence/code backtick when the cut lands inside
  // one, and only ever shrink the budget so the result stays <= MAX_CHARS.
  let suffix = ELLIPSIS;
  let available = MAX_CHARS - suffix.length;
  let cut = "";
  for (let attempt = 0; attempt < 5; attempt += 1) {
    cut = sliceSafe(available).replace(/\s+$/, "");
    const unclosedFence = countOccurrences(cut, "```") % 2 === 1;
    const unclosedTick = !unclosedFence && countOccurrences(cut, "`") % 2 === 1;
    const requiredSuffix = unclosedFence
      ? ELLIPSIS + "\n```"
      : unclosedTick
        ? ELLIPSIS + "`"
        : ELLIPSIS;
    const requiredAvailable = MAX_CHARS - requiredSuffix.length;
    if (requiredSuffix === suffix && requiredAvailable >= available) break;
    suffix = requiredSuffix;
    available = Math.min(available, requiredAvailable);
  }

  // Prefer ending on a word boundary for prose. When a closing marker had to
  // be appended the cut already ends at a code boundary, so leave it alone.
  // Never apply the backtrack if it would leave an unmatched backtick (e.g.
  // trimming the tail of a complete inline code span); keep the balanced cut.
  if (suffix === ELLIPSIS) {
    const wordBoundary = cut.replace(/\S+$/, "").replace(/\s+$/, "");
    if (
      wordBoundary.length > 0 &&
      countOccurrences(wordBoundary, "`") % 2 === 0
    ) {
      cut = wordBoundary;
    }
  }
  return cut + suffix;
}
// END card-description-preview-pure

// BEGIN session-insights-pure
// Pure, DOM-free session-insights helpers. tests/session_insights_pure.rs
// extracts this block and executes it with node/gjs, so keep it self-contained:
// no DOM and no other app.js helpers.
function sessionInsightsNumber(value) {
  if (value == null || value === "") return null;
  const n = Number(value);
  return Number.isFinite(n) ? n : null;
}

function sessionInsightsCount(value) {
  const n = sessionInsightsNumber(value);
  if (n == null) return "";
  const abs = Math.abs(n);
  if (abs >= 1000000) return (n / 1000000).toFixed(1).replace(/\.0$/, "") + "M";
  if (abs >= 1000) return (n / 1000).toFixed(1).replace(/\.0$/, "") + "k";
  return String(Math.round(n));
}

function sessionInsightsCurrency(value) {
  const n = sessionInsightsNumber(value);
  if (n == null) return "";
  if (n === 0) return "$0";
  if (Math.abs(n) < 0.01) return "$" + n.toFixed(4);
  return "$" + n.toFixed(2);
}

function sessionInsightsDuration(value) {
  const n = sessionInsightsNumber(value);
  if (n == null) return "";
  const total = Math.max(0, Math.round(n));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  if (h > 0) return h + "h " + m + "m " + s + "s";
  if (m > 0) return m + "m " + s + "s";
  return s + "s";
}

function sessionInsightsRate(value) {
  const n = sessionInsightsNumber(value);
  if (n == null) return "";
  return n.toFixed(1).replace(/\.0$/, "") + " tok/s";
}

function sessionInsightsPercent(value) {
  const n = sessionInsightsNumber(value);
  if (n == null) return "";
  return (n * 100).toFixed(1).replace(/\.0$/, "") + "%";
}

// Build the TUI-style session insights model: { title, context, rows }.
// context.limit/percent stay null unless modelLimit is a positive number;
// rows only include metrics whose underlying data actually exists.
function sessionInsightsModel(sessionInfo, messages, modelLimit) {
  const info = sessionInfo && typeof sessionInfo === "object" ? sessionInfo : {};
  const msgs = Array.isArray(messages) ? messages : [];
  const title = typeof info.title === "string" && info.title.trim()
    ? info.title.trim()
    : (info.id != null ? String(info.id) : "Session");

  const tokensRaw = info.tokens && typeof info.tokens === "object" ? info.tokens : null;
  let input = null;
  let output = null;
  let reasoning = null;
  let cacheRead = null;
  let cacheWrite = null;
  let total = null;

  if (tokensRaw) {
    input = sessionInsightsNumber(tokensRaw.input);
    output = sessionInsightsNumber(tokensRaw.output);
    reasoning = sessionInsightsNumber(tokensRaw.reasoning);
    total = sessionInsightsNumber(tokensRaw.total);
    const cacheRaw = tokensRaw.cache && typeof tokensRaw.cache === "object" ? tokensRaw.cache : null;
    if (cacheRaw) {
      cacheRead = sessionInsightsNumber(cacheRaw.read);
      cacheWrite = sessionInsightsNumber(cacheRaw.write);
    }
  } else if (msgs.length > 0) {
    // No session-info tokens: aggregate the per-message token stats instead.
    let sawInput = false;
    let sawOutput = false;
    let sawReasoning = false;
    let sawCacheRead = false;
    let sawCacheWrite = false;
    input = 0;
    output = 0;
    reasoning = 0;
    cacheRead = 0;
    cacheWrite = 0;
    msgs.forEach((m) => {
      if (!m || typeof m !== "object") return;
      const t = m.tokens && typeof m.tokens === "object" ? m.tokens : null;
      if (!t) return;
      const i = sessionInsightsNumber(t.input);
      const o = sessionInsightsNumber(t.output);
      const r = sessionInsightsNumber(t.reasoning);
      if (i != null) { input += i; sawInput = true; }
      if (o != null) { output += o; sawOutput = true; }
      if (r != null) { reasoning += r; sawReasoning = true; }
      const c = t.cache && typeof t.cache === "object" ? t.cache : null;
      if (c) {
        const cr = sessionInsightsNumber(c.read);
        const cw = sessionInsightsNumber(c.write);
        if (cr != null) { cacheRead += cr; sawCacheRead = true; }
        if (cw != null) { cacheWrite += cw; sawCacheWrite = true; }
      }
    });
    if (!sawInput) input = null;
    if (!sawOutput) output = null;
    if (!sawReasoning) reasoning = null;
    if (!sawCacheRead) cacheRead = null;
    if (!sawCacheWrite) cacheWrite = null;
  }

  let used = total;
  if (used == null) {
    const parts = [input, output, reasoning, cacheRead, cacheWrite].filter((n) => n != null);
    used = parts.length ? parts.reduce((a, b) => a + b, 0) : null;
  }
  const limitNum = sessionInsightsNumber(modelLimit);
  const limit = limitNum != null && limitNum > 0 ? limitNum : null;
  const percent = used != null && limit != null ? (used / limit) * 100 : null;
  const context = { used: used, limit: limit, percent: percent };

  const timeRaw = info.time && typeof info.time === "object" ? info.time : null;
  const created = timeRaw ? sessionInsightsNumber(timeRaw.created) : null;
  const completed = timeRaw ? sessionInsightsNumber(timeRaw.completed) : null;
  const durationSec = created != null && completed != null && completed >= created
    ? (completed - created) / 1000
    : null;

  const rows = [];
  const assistantMsgs = msgs.filter((m) => m && typeof m === "object" && m.role === "assistant");
  if (msgs.length > 0) {
    const steps = assistantMsgs.length > 0 ? assistantMsgs.length : msgs.length;
    rows.push({ label: "Steps", value: String(steps) });
  }
  if (input != null) rows.push({ label: "Input", value: sessionInsightsCount(input) });
  if (output != null) rows.push({ label: "Output", value: sessionInsightsCount(output) });
  if (reasoning != null && reasoning > 0) {
    rows.push({ label: "Reasoning", value: sessionInsightsCount(reasoning) });
  }
  if (cacheRead != null && cacheRead > 0) {
    rows.push({ label: "Cache Read", value: sessionInsightsCount(cacheRead) });
    const denom = (input != null ? input : 0) + cacheRead;
    if (denom > 0) rows.push({ label: "Cache Rate", value: sessionInsightsPercent(cacheRead / denom) });
  }
  if (total != null) rows.push({ label: "Total", value: sessionInsightsCount(total) });
  const cost = sessionInsightsNumber(info.cost);
  if (cost != null) rows.push({ label: "Est. Cost", value: sessionInsightsCurrency(cost) });
  if (output != null && durationSec != null && durationSec > 0) {
    rows.push({ label: "TPS", value: sessionInsightsRate(output / durationSec) });
  }
  if (assistantMsgs.length > 0 && created != null) {
    const firstTime = assistantMsgs[0].time && typeof assistantMsgs[0].time === "object"
      ? assistantMsgs[0].time
      : null;
    const firstCreated = firstTime ? sessionInsightsNumber(firstTime.created) : null;
    if (firstCreated != null && firstCreated >= created) {
      const ttft = firstCreated - created;
      rows.push({
        label: "TTFT",
        value: ttft >= 1000 ? sessionInsightsDuration(ttft / 1000) : Math.round(ttft) + "ms",
      });
    }
  }
  if (durationSec != null) rows.push({ label: "Run Time", value: sessionInsightsDuration(durationSec) });

  return { title: title, context: context, rows: rows };
}

// Compact transcript footer pieces for one turn: only present values, so
// sparse/empty turns yield an empty parts array and interrupted/errored turns
// surface that state explicitly.
function turnFooterParts(message) {
  const msg = message && typeof message === "object" ? message : {};
  const parts = [];
  const agent = typeof msg.agent === "string" && msg.agent.trim() ? msg.agent.trim() : "";
  if (agent) parts.push(agent);
  let model = "";
  if (typeof msg.model === "string") {
    model = msg.model.trim();
  } else if (msg.model && typeof msg.model === "object") {
    model = [msg.model.providerID, msg.model.id]
      .filter((v) => typeof v === "string" && v.trim())
      .map((v) => v.trim())
      .join("/");
  }
  if (model) parts.push(model);
  const time = msg.time && typeof msg.time === "object" ? msg.time : null;
  const created = time ? sessionInsightsNumber(time.created) : null;
  const completed = time ? sessionInsightsNumber(time.completed) : null;
  if (created != null && completed != null && completed > created) {
    const durationSec = (completed - created) / 1000;
    parts.push(sessionInsightsDuration(durationSec));
    const tokens = msg.tokens && typeof msg.tokens === "object" ? msg.tokens : null;
    const output = tokens ? sessionInsightsNumber(tokens.output) : null;
    if (output != null && output > 0 && durationSec > 0) {
      parts.push(sessionInsightsRate(output / durationSec));
    }
  }
  const finish = String(msg.finish || msg.rawFinish || "").trim().toLowerCase();
  const interrupted =
    msg.interrupted === true ||
    finish === "interrupted" ||
    finish === "aborted" ||
    finish === "cancelled" ||
    finish === "canceled";
  if (interrupted) parts.push("interrupted");
  const errored = !!msg.error || finish === "error" || finish === "failed";
  if (errored) {
    let detail = "error";
    if (typeof msg.error === "string" && msg.error.trim()) {
      detail = "error: " + msg.error.trim();
    } else if (msg.error && typeof msg.error === "object") {
      const name = typeof msg.error.name === "string" && msg.error.name.trim() ? msg.error.name.trim() : "";
      const text = typeof msg.error.message === "string" && msg.error.message.trim() ? msg.error.message.trim() : "";
      const bits = [name, text].filter(Boolean).join(": ");
      detail = bits ? "error: " + bits : "error";
    }
    parts.push(detail);
  }
  return { parts: parts };
}
// END session-insights-pure

// ---------------------------------------------------------------------------
// Session insights UI + composer status line (both chat surfaces).
// Per-tab state lives on the chat tab objects (`insightsExpanded`,
// `insightsData`, `insightsContext`, `composerControls`) so switching tabs
// restores each tab's panel and status independently. The panel is collapsed
// by default and refreshes when its tab becomes active again.

let sessionInsightsRequestSeq = 0;

function sessionInsightsTabIsCoordinator(tab) {
  return !tab || tab.kind === "coordinator" || tab.id === "coordinator";
}

function sessionInsightsElements(tab) {
  const prefix = sessionInsightsTabIsCoordinator(tab)
    ? "coordinator-insights"
    : "session-insights";
  return {
    toggle: $(prefix + "-toggle"),
    panel: $(prefix + "-panel"),
    status: $(prefix + "-status"),
    title: $(prefix + "-title"),
    context: $(prefix + "-context"),
    rows: $(prefix + "-rows"),
  };
}

function setSessionInsightsText(el, value) {
  if (el) el.textContent = value == null ? "" : String(value);
}

function sessionInsightsSetStatus(elements, text, busy) {
  if (!elements) return;
  if (elements.status) elements.status.textContent = text || "";
  if (elements.panel) {
    elements.panel.setAttribute("aria-busy", busy ? "true" : "false");
  }
}

function sessionInsightsClearContent(elements) {
  if (!elements) return;
  setSessionInsightsText(elements.title, "");
  setSessionInsightsText(elements.context, "");
  if (elements.rows) elements.rows.innerHTML = "";
}

function sessionInsightsContextText(context) {
  if (!context || typeof context !== "object") return "";
  const used = sessionInsightsNumber(context.used);
  if (used == null) return "";
  const usedText = sessionInsightsCount(used);
  const limit = sessionInsightsNumber(context.limit);
  const percent = sessionInsightsNumber(context.percent);
  if (limit != null && limit > 0 && percent != null) {
    return usedText + " / " + sessionInsightsCount(limit) +
      " (" + sessionInsightsPercent(percent / 100) + ")";
  }
  return usedText;
}

function sessionInsightsRenderRows(rowsEl, rows) {
  if (!rowsEl) return;
  rowsEl.innerHTML = "";
  for (const row of Array.isArray(rows) ? rows : []) {
    if (!row || typeof row !== "object") continue;
    const rowEl = document.createElement("div");
    rowEl.className = "session-insights-row";
    const labelEl = document.createElement("span");
    labelEl.className = "session-insights-row-label";
    labelEl.textContent = row.label == null ? "" : String(row.label);
    const valueEl = document.createElement("span");
    valueEl.className = "session-insights-row-value";
    valueEl.textContent = row.value == null ? "" : String(row.value);
    rowEl.appendChild(labelEl);
    rowEl.appendChild(valueEl);
    rowsEl.appendChild(rowEl);
  }
}

function sessionInsightsApplyModel(tab, model, info) {
  if (!model || !tab) return;
  const elements = sessionInsightsElements(tab);
  setSessionInsightsText(elements.title, model.title || "");
  setSessionInsightsText(elements.context, sessionInsightsContextText(model.context));
  sessionInsightsRenderRows(elements.rows, model.rows);
  sessionInsightsSetStatus(elements, "", false);
  tab.insightsData = model;
  tab.insightsContext = model.context || null;
  tab.insightsInfo = info && typeof info === "object" ? info : null;
  tab.insightsSessionId = sessionInsightsTargetSessionId(tab);
  tab.insightsRendered = true;
  if (chatTabsActive(chatTabsState) === tab) updateComposerStatus();
}

function sessionInsightsApplyToggle(tab) {
  const elements = sessionInsightsElements(tab);
  const expanded = !!(tab && tab.insightsExpanded === true);
  if (elements.toggle) elements.toggle.setAttribute("aria-expanded", expanded ? "true" : "false");
  if (elements.panel) elements.panel.hidden = !expanded;
}

function sessionInsightsModelId(entry) {
  if (!entry || typeof entry !== "object") return "";
  return String(
    entry.modelID || entry.modelId || entry.model_id || entry.id || ""
  ).trim();
}

function sessionInsightsProviderOwner(entry) {
  if (!entry || typeof entry !== "object") return "";
  return String(
    entry.providerID || entry.provider_id || entry.providerId || ""
  ).trim();
}

function sessionInsightsModelLimit(info) {
  const infoObj = info && typeof info === "object" ? info : {};
  const modelObj = infoObj.model && typeof infoObj.model === "object" ? infoObj.model : {};
  const providerId = String(
    infoObj.provider_id || infoObj.providerID ||
    sessionInsightsProviderOwner(modelObj) || ""
  ).trim();
  const modelId = String(
    infoObj.model_id || infoObj.modelID ||
    sessionInsightsModelId(modelObj) || ""
  ).trim();
  const limitContext = (limit) => {
    if (!limit || typeof limit !== "object") return null;
    const value = sessionInsightsNumber(limit.context);
    return value != null && value > 0 ? value : null;
  };
  const direct = limitContext(infoObj.limit);
  if (direct != null) return direct;
  if (!modelId) return null;
  const matchesProvider = (entry) => {
    if (!providerId) return true;
    const owner = sessionInsightsProviderOwner(entry);
    return !owner || owner === providerId;
  };
  for (const model of Array.isArray(allModels) ? allModels : []) {
    if (sessionInsightsModelId(model) !== modelId || !matchesProvider(model)) continue;
    const limit = limitContext(model.limit);
    if (limit != null) return limit;
    const legacy = sessionInsightsNumber(model.context);
    if (legacy != null && legacy > 0) return legacy;
  }
  for (const provider of Array.isArray(allProviders) ? allProviders : []) {
    if (!provider || typeof provider !== "object") continue;
    const owner = String(
      provider.id || provider.providerID || provider.providerId || provider.name || ""
    ).trim();
    if (providerId && owner && owner !== providerId) continue;
    const models = Array.isArray(provider.models) ? provider.models : [];
    for (const model of models) {
      if (sessionInsightsModelId(model) !== modelId) continue;
      const limit = limitContext(model.limit);
      if (limit != null) return limit;
    }
  }
  return null;
}

function sessionInsightsTargetSessionId(tab) {
  if (sessionInsightsTabIsCoordinator(tab)) {
    return String(coordinatorUpstreamSessionId || "").trim();
  }
  const card = tab && tab.card ? tab.card : null;
  return String(
    (tab && (tab.viewedSessionId || tab.sessionId)) ||
    (card && card.session_id) || ""
  ).trim();
}

function sessionInsightsCardId(tab) {
  const card = tab && tab.card ? tab.card : null;
  return String((tab && tab.cardId) || (card && card.id) || "").trim();
}

function sessionInfoUrl(cardId, sessionId) {
  const card = String(cardId || "").trim();
  const session = String(sessionId || "").trim();
  if (card) {
    return `/api/cards/${encodeURIComponent(card)}/session-info` +
      (session ? `?session_id=${encodeURIComponent(session)}` : "");
  }
  return session ? `/api/sessions/${encodeURIComponent(session)}/info` : "";
}

function sessionInsightsActiveMessages(tab) {
  if (sessionInsightsTabIsCoordinator(tab)) {
    return Array.isArray(coordinatorTranscriptMessages) ? coordinatorTranscriptMessages : [];
  }
  if (tab && Array.isArray(tab.messages) && tab.messages.length) return tab.messages;
  if (tab && !tab.viewedSessionId && Array.isArray(sessionTranscriptMessages) && sessionTranscriptMessages.length) {
    return sessionTranscriptMessages;
  }
  return [];
}

async function fetchSessionInsightsInfo(tab) {
  const sessionId = sessionInsightsTargetSessionId(tab);
  if (sessionInsightsTabIsCoordinator(tab)) {
    if (!sessionId) throw new Error("No coordinator session is active.");
    return fetchJson(sessionInfoUrl("", sessionId));
  }
  const url = sessionInfoUrl(sessionInsightsCardId(tab), sessionId);
  if (!url) throw new Error("No session is selected.");
  return fetchJson(url);
}

function sessionInsightsMessagesUrl(tab) {
  const cardId = sessionInsightsCardId(tab);
  if (!cardId) return "";
  const viewed = String((tab && tab.viewedSessionId) || "").trim();
  const base = String(
    (tab && tab.sessionId) || (tab && tab.card && tab.card.session_id) || ""
  ).trim();
  if (viewed && viewed !== base) {
    return `/api/cards/${encodeURIComponent(cardId)}/sessions/${encodeURIComponent(viewed)}/messages`;
  }
  return `/api/cards/${encodeURIComponent(cardId)}/messages`;
}

async function fetchSessionInsightsMessages(tab) {
  const existing = sessionInsightsActiveMessages(tab);
  if (existing.length) return existing;
  if (sessionInsightsTabIsCoordinator(tab)) return existing;
  const url = sessionInsightsMessagesUrl(tab);
  if (!url) return existing;
  try {
    const data = await fetchJson(url);
    return Array.isArray(data) ? data : asArray(data, ["messages", "data"]);
  } catch (e) {
    return existing;
  }
}

async function renderSessionInsights() {
  const tab = chatTabsActive(chatTabsState);
  if (!tab) return null;
  const elements = sessionInsightsElements(tab);
  const seq = ++sessionInsightsRequestSeq;
  if (!tab.insightsData) sessionInsightsClearContent(elements);
  sessionInsightsSetStatus(elements, "Loading insights…", true);
  try {
    const info = await fetchSessionInsightsInfo(tab);
    if (seq !== sessionInsightsRequestSeq) return null;
    if (chatTabsActive(chatTabsState) !== tab) return null;
    const messages = await fetchSessionInsightsMessages(tab);
    if (seq !== sessionInsightsRequestSeq) return null;
    if (chatTabsActive(chatTabsState) !== tab) return null;
    const model = sessionInsightsModel(info, messages, sessionInsightsModelLimit(info));
    sessionInsightsApplyModel(tab, model, info);
    return model;
  } catch (e) {
    if (seq !== sessionInsightsRequestSeq) return null;
    if (chatTabsActive(chatTabsState) !== tab) return null;
    tab.insightsData = null;
    tab.insightsContext = null;
    tab.insightsRendered = false;
    tab.insightsSessionId = "";
    sessionInsightsClearContent(elements);
    const detail = e && e.message ? String(e.message) : String(e || "");
    sessionInsightsSetStatus(
      elements,
      "Session insights error: unavailable" + (detail ? " (" + detail + ")" : ""),
      false
    );
    updateComposerStatus();
    return null;
  }
}

function refreshActiveSessionInsightsIfNeeded(tab) {
  if (!tab) return;
  if (tab.insightsRendered === true || tab.insightsExpanded === true) {
    renderSessionInsights().catch(() => {});
  }
}

function refreshActiveTabInsightsIfSessionChanged(tab) {
  if (!tab || chatTabsActive(chatTabsState) !== tab) return;
  if (tab.insightsRendered !== true && tab.insightsExpanded !== true) return;
  if (String(tab.insightsSessionId || "") === sessionInsightsTargetSessionId(tab)) return;
  renderSessionInsights().catch(() => {});
}

function restoreActiveTabInsights(tab) {
  if (!tab) return;
  sessionInsightsApplyToggle(tab);
  if (tab.insightsData) {
    sessionInsightsApplyModel(tab, tab.insightsData, tab.insightsInfo);
  } else {
    const elements = sessionInsightsElements(tab);
    sessionInsightsClearContent(elements);
    sessionInsightsSetStatus(elements, "", false);
  }
  refreshActiveSessionInsightsIfNeeded(tab);
}

function toggleSessionInsights(activeTab, surface) {
  let target = activeTab || chatTabsActive(chatTabsState);
  if (surface === "coordinator" && !sessionInsightsTabIsCoordinator(target)) {
    target = findChatTabById("coordinator") || target;
  } else if (surface === "session" && sessionInsightsTabIsCoordinator(target)) {
    target = activeSessionChatTab() || target;
  }
  if (!target) return null;
  target.insightsExpanded = !(target.insightsExpanded === true);
  sessionInsightsApplyToggle(target);
  if (
    target.insightsExpanded &&
    chatTabsActive(chatTabsState) === target &&
    (
      !target.insightsRendered ||
      String(target.insightsSessionId || "") !== sessionInsightsTargetSessionId(target)
    )
  ) {
    renderSessionInsights().catch(() => {});
  }
  return target;
}

function initSessionInsightsUi() {
  const surfaces = [
    { surface: "session", prefix: "session-insights" },
    { surface: "coordinator", prefix: "coordinator-insights" },
  ];
  for (const item of surfaces) {
    const toggle = $(item.prefix + "-toggle");
    if (toggle && toggle.dataset && toggle.dataset.sessionInsightsWired !== "1") {
      toggle.dataset.sessionInsightsWired = "1";
      toggle.setAttribute("aria-expanded", "false");
      toggle.addEventListener("click", () => {
        toggleSessionInsights(chatTabsActive(chatTabsState), item.surface);
      });
    }
    const panel = $(item.prefix + "-panel");
    if (panel && panel.dataset && panel.dataset.sessionInsightsInitialized !== "1") {
      panel.dataset.sessionInsightsInitialized = "1";
      panel.hidden = true;
      panel.setAttribute("aria-busy", "false");
    }
  }
}

function composerControlElements() {
  return {
    provider: $("chat-provider-select"),
    model: $("chat-model-select"),
    agent: $("chat-agent-select"),
    variant: $("chat-variant-input"),
  };
}

function composerControlsSnapshot() {
  const els = composerControlElements();
  return {
    provider: els.provider ? String(els.provider.value || "").trim() : "",
    model: els.model ? String(els.model.value || "").trim() : "",
    agent: els.agent ? String(els.agent.value || "").trim() : "",
    variant: els.variant ? String(els.variant.value || "").trim() : "",
  };
}

function applyComposerControlsSnapshot(snapshot) {
  if (!snapshot || typeof snapshot !== "object") return;
  const els = composerControlElements();
  if (els.provider) els.provider.value = String(snapshot.provider || "");
  if (els.model) els.model.value = String(snapshot.model || "");
  if (els.agent) els.agent.value = String(snapshot.agent || "");
  if (els.variant) els.variant.value = String(snapshot.variant || "");
}

function saveActiveTabComposerState() {
  const active = chatTabsActive(chatTabsState);
  if (!active) return;
  active.composerControls = composerControlsSnapshot();
}

function composerStatusFallback(tab) {
  const info = tab && tab.insightsInfo && typeof tab.insightsInfo === "object" ? tab.insightsInfo : null;
  const card = tab && tab.card && typeof tab.card === "object" ? tab.card : null;
  const modelObj = info && info.model && typeof info.model === "object" ? info.model : {};
  let provider = "";
  let model = "";
  let agent = "";
  let variant = "";
  if (info) {
    agent = info.agent || "";
    provider = info.provider_id || info.providerID || modelObj.providerID || modelObj.provider_id || "";
    model = info.model_id || info.modelID || modelObj.id || modelObj.modelID || modelObj.model_id || "";
    variant = info.variant || modelObj.variant || "";
  }
  if (card) {
    agent = agent || card.agent_slug || card.agent_id || "";
    provider = provider || card.agent_provider_id || card.model_provider_id || "";
    model = model || card.agent_model_id || card.model_id || "";
    variant = variant || card.agent_variant || card.model_variant || "";
  }
  return {
    provider: String(provider || "").trim(),
    model: String(model || "").trim(),
    agent: String(agent || "").trim(),
    variant: String(variant || "").trim(),
  };
}

function updateComposerStatus() {
  const active = chatTabsActive(chatTabsState);
  if (!active) return "";
  const coordinator = sessionInsightsTabIsCoordinator(active);
  const controls = composerControlsSnapshot();
  active.composerControls = controls;
  const fallback = composerStatusFallback(active);
  const agent = controls.agent || fallback.agent;
  const provider = controls.provider || fallback.provider;
  const model = controls.model || fallback.model;
  const variant = controls.variant || fallback.variant;
  const parts = [];
  if (agent) parts.push(agent);
  if (model) parts.push(provider ? provider + "/" + model : model);
  if (variant) parts.push(variant);
  const contextText = sessionInsightsContextText(active.insightsContext);
  if (contextText) parts.push(contextText);
  const text = parts.join(" · ");
  active.composerStatusText = text;
  const statusEl = $(coordinator ? "coordinator-chat-composer-status" : "session-chat-composer-status");
  if (statusEl) statusEl.textContent = text;
  return text;
}

function restoreActiveTabComposerState(tab) {
  if (!tab) {
    updateComposerStatus();
    return;
  }
  if (tab.composerControls) {
    applyComposerControlsSnapshot(tab.composerControls);
  } else {
    applyComposerControlsSnapshot({ provider: "", model: "", agent: "", variant: "" });
  }
  updateComposerStatus();
}

function applyCoordinatorChatComposerSettings(settings) {
  const s = settings && typeof settings === "object" ? settings : {};
  const provider = String(s.provider_id || "").trim();
  const model = String(s.model_id || "").trim();
  const agent = String(s.agent_slug || "").trim();
  const variant = String(s.variant || "").trim();
  const coordinatorTab = findChatTabById("coordinator");
  if (coordinatorTab) {
    coordinatorTab.composerControls = { provider, model, agent, variant };
  }
  if (!sessionInsightsTabIsCoordinator(chatTabsActive(chatTabsState))) return;
  populateChatProviderSelect(provider);
  populateChatModelSelect(provider, model);
  populateChatAgentSelect(agent);
  const variantEl = $("chat-variant-input");
  if (variantEl) variantEl.value = variant;
  updateComposerStatus();
}

function wireComposerStatusControls() {
  for (const id of ["chat-provider-select", "chat-model-select", "chat-agent-select", "chat-variant-input"]) {
    const el = $(id);
    if (!el || !el.dataset || el.dataset.composerStatusWired === "1") continue;
    el.dataset.composerStatusWired = "1";
    el.addEventListener("change", () => { updateComposerStatus(); });
    el.addEventListener("input", () => { updateComposerStatus(); });
  }
}

// ---------------------------------------------------------------------------
// Description editor: Write / Preview tabs + clickable checklist preview

let descriptionEditorMode = "preview";

function setDescriptionEditorMode(mode) {
  descriptionEditorMode = mode === "preview" ? "preview" : "write";
  const writePane = $("drawer-description-write-pane");
  const previewPane = $("drawer-description-preview-pane");
  const writeTab = $("drawer-description-write-tab");
  const previewTab = $("drawer-description-preview-tab");
  if (writePane) writePane.hidden = descriptionEditorMode !== "write";
  if (previewPane) previewPane.hidden = descriptionEditorMode !== "preview";
  if (writeTab) {
    writeTab.classList.toggle("active", descriptionEditorMode === "write");
    writeTab.setAttribute("aria-selected", descriptionEditorMode === "write" ? "true" : "false");
  }
  if (previewTab) {
    previewTab.classList.toggle("active", descriptionEditorMode === "preview");
    previewTab.setAttribute("aria-selected", descriptionEditorMode === "preview" ? "true" : "false");
  }
  if (descriptionEditorMode === "preview") renderDescriptionPreview();
}

function updateDrawerChecklistProgress() {
  const badge = $("drawer-checklist-progress");
  if (!badge) return;
  const textarea = $("drawer-description");
  const progress = checklistProgress(textarea ? textarea.value : "");
  if (progress.total > 0) {
    badge.hidden = false;
    badge.textContent = "☑ " + progress.done + "/" + progress.total;
    badge.title = "Checklist: " + progress.done + " of " + progress.total + " done";
    badge.classList.toggle("checklist-complete", progress.done === progress.total);
  } else {
    badge.hidden = true;
    badge.textContent = "";
  }
}

function renderDescriptionPreview() {
  const preview = $("drawer-description-preview");
  if (!preview) return;
  const textarea = $("drawer-description");
  const markdown = textarea ? textarea.value : "";
  if (!markdown.trim()) {
    preview.innerHTML = '<p class="muted">Nothing to preview yet.</p>';
  } else {
    // Reuses markdownLite (which escapes HTML first); checklist items
    // render as clickable checkboxes (interactiveChecklist).
    preview.innerHTML = markdownLite(markdown, { interactiveChecklist: true });
  }
  updateDrawerChecklistProgress();
}

// Persist a preview-checkbox toggle back into the saved Markdown:
// when the textarea matches the saved description we use the dedicated
// checklist toggle endpoint; otherwise we PATCH the edited Markdown
// description so unsaved edits are preserved.
async function toggleChecklistItem(index, checked, checkboxEl) {
  if (!currentCard) return;
  const textarea = $("drawer-description");
  const markdown = textarea ? textarea.value : (currentCard.description || "");
  const updatedMarkdown = setChecklistItemChecked(markdown, index, checked);
  if (updatedMarkdown === null) {
    setMessage("Checklist item not found in description");
    renderDescriptionPreview();
    return;
  }
  if (checkboxEl) checkboxEl.disabled = true;
  try {
    let updatedCard;
    if (markdown === (currentCard.description || "")) {
      updatedCard = await fetchJson(
        `/api/cards/${currentCard.id}/checklist/toggle`,
        jsonOptions("POST", { index: index, checked: checked })
      );
    } else {
      updatedCard = await fetchJson(
        `/api/cards/${currentCard.id}`,
        jsonOptions("PATCH", { description: updatedMarkdown })
      );
    }
    if (updatedCard) {
      currentCard = updatedCard;
      if (textarea) textarea.value = updatedCard.description || updatedMarkdown;
    } else if (textarea) {
      textarea.value = updatedMarkdown;
    }
    renderDescriptionPreview();
    await loadBoard(currentProjectId);
  } catch (e) {
    setMessage("Failed to save checklist item: " + e.message);
    renderDescriptionPreview();
  }
}

function sessionAgentLabel(msg) {
  if (!msg || typeof msg !== "object") return "";
  return msg.agent || msg.agent_slug || msg.agent_name || "";
}

function sessionModelRef(msg, card) {
  const model = msg ? msg.model : null;
  if (typeof model === "string" && model) return model;
  if (model && typeof model === "object") {
    const providerID = model.providerID || model.providerId || model.provider_id || "";
    const modelId = model.id || model.modelID || model.modelId || model.model_id || "";
    if (modelId || providerID) {
      return formatProviderModel(providerID || null, modelId || null, model.variant || null);
    }
  }
  if (msg && (msg.providerID || msg.providerId || msg.model_id || msg.modelID || msg.modelId)) {
    return formatProviderModel(
      msg.providerID || msg.providerId || msg.provider_id || null,
      msg.model_id || msg.modelID || msg.modelId || null,
      msg.variant || null
    );
  }
  if (card && card.agent_model_id) {
    return formatProviderModel(card.agent_provider_id, card.agent_model_id, card.agent_variant);
  }
  if (card) {
    const label = cardModelLabel(card);
    if (label && label !== "default model") return label;
  }
  return "";
}

function sessionTimeLabel(msg) {
  if (!msg) return "";
  const t = msg.time;
  if (t && typeof t === "object") {
    if (typeof t.created === "number") return new Date(t.created).toLocaleString();
    if (typeof t.created === "string") return t.created;
    if (typeof t.completed === "number") return new Date(t.completed).toLocaleString();
  }
  if (typeof t === "number") return new Date(t).toLocaleString();
  if (typeof t === "string") return t;
  if (typeof msg.created_at === "string") return msg.created_at;
  if (typeof msg.created === "number") return new Date(msg.created).toLocaleString();
  if (typeof msg.created === "string") return msg.created;
  return "";
}

function sessionCompactCount(value) {
  const n = Number(value);
  if (!Number.isFinite(n) || n <= 0) return "";
  if (n >= 1000000) return (n / 1000000).toFixed(1).replace(/\.0$/, "") + "M";
  if (n >= 1000) return (n / 1000).toFixed(1).replace(/\.0$/, "") + "k";
  return String(Math.round(n));
}

// Compact per-message usage line (tokens/cost/duration are optional upstream
// data): e.g. "1.2k in · 300 out · $0.0042 · 2.3s". Empty when absent.
function sessionUsageLabel(msg) {
  if (!msg || typeof msg !== "object") return "";
  const usage = msg.usage && typeof msg.usage === "object" ? msg.usage : {};
  const tokens = msg.tokens && typeof msg.tokens === "object" ? msg.tokens
    : usage.tokens && typeof usage.tokens === "object" ? usage.tokens : null;
  const parts = [];
  if (tokens) {
    const cache = tokens.cache && typeof tokens.cache === "object" ? tokens.cache : {};
    const input = sessionCompactCount(tokens.input);
    const output = sessionCompactCount(tokens.output);
    const reasoning = sessionCompactCount(tokens.reasoning);
    const cached = sessionCompactCount(cache.read != null ? cache.read : cache.input);
    if (input) parts.push(input + " in");
    if (output) parts.push(output + " out");
    if (reasoning) parts.push(reasoning + " reasoning");
    if (cached) parts.push(cached + " cached");
  }
  const costValue = msg.cost != null ? msg.cost : usage.cost;
  const cost = Number(costValue);
  if (Number.isFinite(cost) && cost > 0) {
    parts.push("$" + (cost < 0.01 ? cost.toFixed(4) : cost.toFixed(2)));
  }
  const time = msg.time && typeof msg.time === "object" ? msg.time : null;
  const created = time ? Number(time.created) : NaN;
  const completed = time ? Number(time.completed) : NaN;
  if (Number.isFinite(created) && Number.isFinite(completed) && completed > created) {
    parts.push(((completed - created) / 1000).toFixed(1) + "s");
  }
  return parts.join(" · ");
}

function sessionMetaSpan(className, value) {
  if (value == null || value === "") return "";
  return '<span class="' + className + '">' + escapeHtml(String(value)) + "</span>";
}

function sessionToolOutputText(state) {
  if (!state) return "";
  const content = state.content;
  if (typeof content === "string") return content;
  if (Array.isArray(content)) {
    const parts = [];
    for (const part of content) {
      if (typeof part === "string") parts.push(part);
      else if (part && typeof part.text === "string") parts.push(part.text);
      else if (part && typeof part.content === "string") parts.push(part.content);
      else if (part) {
        try { parts.push(JSON.stringify(part)); } catch (e) { parts.push(String(part)); }
      }
    }
    return parts.join("\n");
  }
  if (typeof state.output === "string") return state.output;
  if (state.output != null) {
    try { return JSON.stringify(state.output, null, 2); } catch (e) { return String(state.output); }
  }
  return "";
}

function sessionToolSummary(input) {
  if (!input || typeof input !== "object") return "";
  const candidate =
    input.filePath || input.path || input.file ||
    input.command ||
    (input.pattern ? "pattern: " + input.pattern : "") ||
    input.query || input.url || input.description || "";
  const text = String(candidate || "").replace(/\s+/g, " ").trim();
  return text.length > 140 ? text.slice(0, 140) + "…" : text;
}

function looksLikeDiff(text) {
  if (!text || typeof text !== "string") return false;
  let markers = 0;
  for (const line of text.split("\n")) {
    if (/^@@ /.test(line) || /^(\+\+\+|---) /.test(line) || /^[+-]\s/.test(line)) markers += 1;
  }
  return markers >= 2;
}

// Render a diff (before/after pair or a unified patch) OpenCode-style:
// file header plus per-line +/-/context rows. Line-diff uses the common
// prefix/suffix trim, which covers the single-hunk edits tools emit.
function sessionDiffLines(diff) {
  const d = diff && typeof diff === "object" ? diff : {};
  let lines = []; // {kind: "add"|"del"|"ctx"|"hunk", text}
  const patch = typeof d.patch === "string" ? d.patch : typeof d.diff === "string" ? d.diff : "";
  if (patch) {
    for (const raw of patch.split("\n")) {
      if (/^@@/.test(raw)) {
        lines.push({ kind: "hunk", text: raw });
      } else if (/^\+\+\+/.test(raw) || /^---/.test(raw)) {
        lines.push({ kind: "ctx", text: raw });
      } else if (raw.startsWith("+")) {
        lines.push({ kind: "add", text: raw });
      } else if (raw.startsWith("-")) {
        lines.push({ kind: "del", text: raw });
      } else {
        lines.push({ kind: "ctx", text: raw });
      }
    }
  } else {
    const before = String(d.before != null ? d.before : d.oldString || "").split("\n");
    const after = String(d.after != null ? d.after : d.newString || "").split("\n");
    let start = 0;
    while (start < before.length && start < after.length && before[start] === after[start]) start += 1;
    let endBefore = before.length;
    let endAfter = after.length;
    while (
      endBefore > start && endAfter > start &&
      before[endBefore - 1] === after[endAfter - 1]
    ) {
      endBefore -= 1;
      endAfter -= 1;
    }
    for (let i = 0; i < start; i++) lines.push({ kind: "ctx", text: " " + before[i] });
    for (let i = start; i < endBefore; i++) lines.push({ kind: "del", text: "-" + before[i] });
    for (let i = start; i < endAfter; i++) lines.push({ kind: "add", text: "+" + after[i] });
    for (let i = endBefore; i < before.length; i++) lines.push({ kind: "ctx", text: " " + before[i] });
  }
  return lines;
}

// Very large tool payloads stay collapsed behind <details> so a long session
// never lays out megabytes of diff/output inline; expanding is on demand.
const LARGE_TOOL_OUTPUT_CHARS = 4000;
const LARGE_TOOL_OUTPUT_LINES = 80;
const LARGE_DIFF_LINES = 120;

function toolOutputIsLarge(text) {
  const value = String(text == null ? "" : text);
  return value.length >= LARGE_TOOL_OUTPUT_CHARS || value.split("\n").length >= LARGE_TOOL_OUTPUT_LINES;
}

function toolOutputSizeLabel(text) {
  const value = String(text == null ? "" : text);
  const lines = value ? value.split("\n").length : 0;
  const kb = value.length / 1024;
  return lines + " lines · " + (kb >= 10 ? Math.round(kb) : kb.toFixed(1)) + " KB";
}

function sessionDiffHtml(diff, fallbackFile, options) {
  const d = diff && typeof diff === "object" ? diff : {};
  const file =
    d.file || d.filePath || d.path || d.filename || fallbackFile || "diff";
  const lines = sessionDiffLines(d);
  const additions = lines.filter((l) => l.kind === "add").length;
  const deletions = lines.filter((l) => l.kind === "del").length;
  let html = '<div class="sv-diff"><div class="sv-diff-file">' + escapeHtml(String(file)) +
    ' <span class="sv-diff-add">+' + additions + ' additions</span>' +
    ' <span class="sv-diff-del">-' + deletions + ' deletions</span></div><pre>';
  for (const line of lines) {
    const cls = line.kind === "add" ? "diff-add sv-diff-add"
      : line.kind === "del" ? "diff-del sv-diff-del"
      : line.kind === "hunk" ? "diff-line sv-diff-hunk" : "diff-line";
    html += '<span class="' + cls + '">' + escapeHtml(line.text || " ") + "</span>";
  }
  html += "</pre></div>";
  const opts = options || {};
  if (opts.collapse === false || lines.length < LARGE_DIFF_LINES) return html;
  return '<details class="sv-diff-details"><summary>Diff · ' + escapeHtml(String(file)) +
    ' · <span class="sv-diff-add">+' + additions + '</span> <span class="sv-diff-del">-' +
    deletions + "</span> · " + lines.length + " lines (expand)</summary>" + html + "</details>";
}

function sessionDiffCandidate(part, state, input) {
  const meta = (state && state.metadata && typeof state.metadata === "object") ? state.metadata : {};
  const candidates = [
    meta.diff,
    part && part.metadata && typeof part.metadata === "object" ? part.metadata.diff : null,
    state && state.diff,
    part && part.diff,
    input && typeof input === "object" ? input.diff : null,
    input && typeof input === "object" && (input.oldString !== undefined || input.before !== undefined)
      ? input
      : null,
  ];
  for (const c of candidates) {
    if (c && typeof c === "object" && (c.before !== undefined || c.after !== undefined || c.patch || c.diff || c.oldString !== undefined)) {
      return c;
    }
  }
  return null;
}

// chat-pure:files:start
function sessionFileHtml(file) {
  if (typeof file === "string") {
    return '<span class="badge sv-file-chip">' + escapeHtml(file) + "</span>";
  }
  if (!file || typeof file !== "object") return "";
  const name = file.name || file.filename || file.path || file.file || "attachment";
  const mime = file.mime || file.type || file.contentType || "";
  const source = (file.source && typeof file.source === "object") ? file.source : {};
  let url = file.url || file.src || source.url || "";
  let data = file.data || source.data || "";
  if (!url && typeof data === "string" && data) {
    if (data.startsWith("data:")) url = data;
    else if (String(mime).startsWith("image/")) url = "data:" + mime + ";base64," + data;
  }
  let html = '<div class="sv-file sv-attachment">';
  if (url && (String(mime).startsWith("image/") || /\.(png|jpe?g|gif|webp)(\?|$)/i.test(String(url)))) {
    html += '<img class="sv-attachment-thumb" src="' + escapeHtml(String(url)) + '" alt="' + escapeHtml(String(name)) + '">';
  }
  html += '<span class="badge sv-file-chip sv-attachment-name">' + escapeHtml(String(name)) +
    (mime ? " · " + escapeHtml(String(mime)) : "") + "</span></div>";
  return html;
}

function sessionAttachmentHtml(file) {
  return sessionFileHtml(file);
}

function sessionFileParts(msg) {
  const parts = [];
  if (!msg || typeof msg !== "object") return parts;
  for (const f of Array.isArray(msg.files) ? msg.files
    : Array.isArray(msg.attachments) ? msg.attachments : []) parts.push(f);
  // v1 messages carry `content`, v2 (and stored fallback rows) carry
  // `parts`; file parts may arrive in either.
  for (const list of [msg.content, msg.parts]) {
    if (!Array.isArray(list)) continue;
    for (const part of list) {
      if (part && typeof part === "object" && String(part.type || "").toLowerCase() === "file") {
        parts.push(part);
      }
    }
  }
  return parts;
}

function sessionFilesHtml(files) {
  if (!Array.isArray(files) || files.length === 0) return "";
  return '<div class="sv-files">' + files.map(sessionAttachmentHtml).join("") + "</div>";
}
// chat-pure:files:end

// chat-pure:toolgroup:start
function chatToolCategory(name) {
  if (typeof name !== "string") return "tools";
  const value = name.trim().toLowerCase();
  if (!value) return "tools";
  const commands = ["bash", "shell", "exec", "command", "terminal", "cmd"];
  const reads = ["read", "glob", "grep", "list", "search", "find"];
  const edits = ["edit", "write", "patch", "replace", "insert", "delete", "remove", "update"];
  for (const keyword of commands) {
    if (value.indexOf(keyword) !== -1) return "commands";
  }
  for (const keyword of reads) {
    if (value.indexOf(keyword) !== -1) return "reads";
  }
  for (const keyword of edits) {
    if (value.indexOf(keyword) !== -1) return "edits";
  }
  return "tools";
}

function chatToolPartType(part) {
  if (!part || typeof part !== "object") return "";
  return String(part.type == null ? "" : part.type).trim().toLowerCase().replace(/_/g, "-");
}

function chatToolGroupItems(parts) {
  if (!Array.isArray(parts)) return [];
  const items = [];
  let current = null;
  const flush = () => {
    if (current && current.length > 0) items.push({ kind: "group", parts: current });
    current = null;
  };
  for (const part of parts) {
    const type = chatToolPartType(part);
    if (type === "tool") {
      if (!current) current = [];
      current.push(part);
    } else if (type === "step-start" || type === "step-finish") {
      if (current) current.push(part);
      else items.push({ kind: "part", part: part });
    } else {
      flush();
      items.push({ kind: "part", part: part });
    }
  }
  flush();
  return items;
}

function chatToolGroupParts(group) {
  if (Array.isArray(group)) return group;
  if (group && typeof group === "object" && Array.isArray(group.parts)) return group.parts;
  return [];
}

function chatToolPartName(part) {
  if (!part || typeof part !== "object") return "";
  if (typeof part.tool === "string" && part.tool.length > 0) return part.tool;
  if (typeof part.name === "string" && part.name.length > 0) return part.name;
  if (part.tool != null) return part.tool;
  if (part.name != null) return part.name;
  return "";
}

function chatToolPartStatus(part) {
  if (!part || typeof part !== "object") return "";
  const state = part.state && typeof part.state === "object" ? part.state : null;
  const raw = state && state.status != null ? state.status : part.status;
  return String(raw == null ? "" : raw).trim().toLowerCase();
}

function chatToolGroupSummary(group) {
  const parts = chatToolGroupParts(group);
  const counts = { commands: 0, reads: 0, edits: 0, tools: 0 };
  let total = 0;
  let running = 0;
  let errors = 0;
  let completed = 0;
  for (const part of parts) {
    if (chatToolPartType(part) !== "tool") continue;
    total += 1;
    counts[chatToolCategory(chatToolPartName(part))] += 1;
    const status = chatToolPartStatus(part);
    if (status === "running" || status === "streaming" || status === "pending") running += 1;
    else if (status === "error") errors += 1;
    else if (status === "completed" || status === "done") completed += 1;
  }
  const segments = [];
  const labels = [
    ["commands", "command", "commands"],
    ["reads", "read", "reads"],
    ["edits", "edit", "edits"],
    ["tools", "tool", "tools"],
  ];
  for (const [key, singular, plural] of labels) {
    const count = counts[key];
    if (count > 0) segments.push(count + " " + (count === 1 ? singular : plural));
  }
  return {
    counts: counts,
    total: total,
    running: running,
    errors: errors,
    completed: completed,
    text: segments.length > 0 ? "+ " + segments.join(", ") : "",
  };
}

function chatToolGroupSignature(group) {
  const parts = chatToolGroupParts(group);
  const fields = [];
  for (const part of parts) {
    if (!part || typeof part !== "object") {
      fields.push([typeof part, part == null ? "" : String(part)]);
      continue;
    }
    fields.push([
      chatToolPartType(part),
      typeof part.id === "string" ? part.id : part.id == null ? "" : String(part.id),
      String(chatToolPartName(part)),
      String(part.name == null ? "" : part.name),
      chatToolPartStatus(part),
    ]);
  }
  return "chat-tool-group:v1:" + parts.length + ":" + JSON.stringify(fields);
}
// chat-pure:toolgroup:end

function sessionToolIcon(status) {
  const icons = { completed: "✓", done: "✓", error: "✗", running: "▶", streaming: "…", pending: "…" };
  const key = String(status || "").toLowerCase();
  return icons[key] || (key ? "…" : "");
}

function sessionToolInputHtml(input) {
  let inputText = "";
  try { inputText = JSON.stringify(input, null, 2); } catch (e) { inputText = String(input); }
  return '<div class="sv-tool-input sv-tool-section"><div class="sv-tool-section-label">Input</div><pre>' +
    escapeHtml(inputText) + "</pre></div>";
}

function sessionToolDiffHtml(part, state, summary) {
  const metadata = (state && typeof state.metadata === "object" && state.metadata) || {};
  const metadataFiles = metadata.files;
  if (Array.isArray(metadataFiles)) {
    for (const f of metadataFiles) {
      if (f && typeof f === "object" && (f.patch || f.diff || f.before !== undefined || f.after !== undefined)) {
        return sessionDiffHtml(
          { file: f.file || f.path || f.filename, patch: f.patch || f.diff, before: f.before, after: f.after },
          summary
        );
      }
    }
  }
  const candidate = sessionDiffCandidate(part, state, null);
  return candidate ? sessionDiffHtml(candidate, summary) : "";
}

// Reasoning/thinking parts render behind a collapsed disclosure (like
// the OpenCode 2 CLI): the summary line names the block and, while the
// part is still streaming (explicit status, or a start time with no end
// time), shows a "thinking" status so live reasoning stays visible in
// collapsed form. Expanding reveals the full reasoning text.
function sessionReasoningHtml(part) {
  const p = part && typeof part === "object" ? part : {};
  const text = typeof p.text === "string" ? p.text
    : typeof p.content === "string" ? p.content : "";
  const explicitStatus = String(p.status || (p.state && p.state.status) || "").trim();
  const time = p.time && typeof p.time === "object" ? p.time : {};
  const started = time.start !== undefined || time.created !== undefined;
  const finished = time.end !== undefined || time.completed !== undefined ||
    time.finishedAt !== undefined;
  const status = explicitStatus || (started && !finished ? "thinking" : "");
  let html = '<details class="sv-reasoning"><summary><span class="sv-reasoning-label">Reasoning</span>';
  if (status) {
    html += ' <span class="sv-reasoning-status">' + escapeHtml(status) + "</span>";
  }
  html += '</summary><div class="sv-reasoning-body">' + markdownLite(text) + "</div></details>";
  return html;
}

function sessionToolHtml(part) {
  const state = (part && typeof part.state === "object" && part.state) || {};
  const status = String(state.status || part.status || "").trim();
  const statusLower = status.toLowerCase();
  const icon = sessionToolIcon(statusLower);
  const toolName = part.name || part.tool || "tool";
  const metadata = (state.metadata && typeof state.metadata === "object") ? state.metadata : {};
  const title = metadata.title || part.title || "";
  const toolClass = "sv-tool" +
    (statusLower === "error" ? " sv-tool-error" : "") +
    (statusLower ? " sv-tool-" + statusLower.replace(/[^a-z0-9-]/g, "") : "");
  // Collapsed by default (like the OpenCode 2 CLI): the tool header is
  // the disclosure summary, so the collapsed line still shows the tool
  // name plus its status icon/status (running, completed, error);
  // expanding reveals the full body (diff, input, output, todos,
  // child-session link, error text). capture/restoreOpenDetails keeps
  // an expanded block open across refetches/streaming re-renders.
  let html = '<details class="' + escapeHtml(toolClass) + '" data-status="' + escapeHtml(status) + '">';
  html += '<summary class="sv-tool-header"><span class="sv-tool-icon">' + escapeHtml(icon) + "</span> " +
    '<span class="sv-tool-name">' + escapeHtml(toolName) + "</span>" +
    (status ? ' <span class="sv-tool-status">' + escapeHtml(status) + "</span>" : "");
  if (title) html += ' <span class="sv-tool-title">' + escapeHtml(title) + "</span>";
  const input = state.input !== undefined ? state.input : part.input;
  const summary = sessionToolSummary(input);
  if (summary && !title) html += ' <span class="sv-tool-summary">' + escapeHtml(summary) + "</span>";
  html += "</summary>";
  html += '<div class="sv-tool-body">';
  // todowrite/todoread tools render as a legible todo list instead of
  // a raw input JSON dump; task (and other delegating) tools carry
  // the child session id in state.metadata.sessionId (task.ts) and
  // get a navigable link into that child transcript.
  const todoList = sessionTodosFromToolPart(part, input, state);
  const childSessionId = sessionSubtaskChildId(part, part.sessionID || "");
  if (todoList) {
    html += sessionTodoListHtml(todoList);
  }
  if (childSessionId) {
    html += '<div class="sv-tool-child-actions">' +
      sessionChildSessionLinkHtml(childSessionId) + "</div>";
  }
  // Rich diff first when the tool carries one (metadata/input/output).
  const diffCandidate = sessionDiffCandidate(part, state, input);
  const outputText = sessionToolOutputText(state);
  const outputContent = Array.isArray(state.content) ? state.content : [];
  const outputDiffPart = outputContent.find(
    (p) => p && typeof p === "object" && String(p.type || "").toLowerCase() === "diff"
  );
  let renderedDiff = false;
  const toolDiffHtml = sessionToolDiffHtml(part, state, summary);
  if (outputDiffPart) {
    html += sessionDiffHtml(outputDiffPart, summary);
    renderedDiff = true;
  } else if (toolDiffHtml) {
    html += toolDiffHtml;
    renderedDiff = true;
  } else if (diffCandidate) {
    html += sessionDiffHtml(diffCandidate, summary);
    renderedDiff = true;
  } else if (outputText && looksLikeDiff(outputText)) {
    html += sessionDiffHtml({ patch: outputText, file: summary || "diff" });
    renderedDiff = true;
  }
  if (input !== undefined && !todoList) {
    html += sessionToolInputHtml(input);
  }
  const outputIsTodoJson = !!(
    todoList && outputText &&
    (outputText.trim().startsWith("{") || outputText.trim().startsWith("["))
  );
  if (outputText && !renderedDiff && !outputIsTodoJson) {
    const largeOutput = toolOutputIsLarge(outputText);
    html += '<div class="sv-tool-output sv-tool-section' + (largeOutput ? " sv-tool-output-large" : "") + '">' +
      '<div class="sv-tool-section-label">Output' +
      (largeOutput
        ? ' <span class="sv-tool-output-size">' + escapeHtml(toolOutputSizeLabel(outputText)) + "</span>"
        : "") +
      "</div><pre>" + escapeHtml(outputText) + "</pre></div>";
  }
  if (state.error) {
    const errorText = typeof state.error === "string" ? state.error : (() => { try { return JSON.stringify(state.error, null, 2); } catch (e) { return String(state.error); } })();
    html += '<pre class="sv-tool-error-text">' + escapeHtml(errorText) + "</pre>";
  } else if (statusLower === "error" && outputText && !renderedDiff) {
    html += '<pre class="sv-tool-error-text">' + escapeHtml(outputText) + "</pre>";
  }
  html += "</div></details>";
  return html;
}

// ---------------------------------------------------------------------------
// Rich OpenCode part types (webui parity): step boundaries, subtasks,
// todos, compaction, snapshots/patches, retries and agent/model
// switches. Real shapes are the v1 SessionV1.Part union (parts carry
// id/sessionID/messageID) and the v2 message-level fields documented
// in tests/session_part_types.rs. Every renderer below is tolerant
// of the spelling variants producers use and escapes all text.

function sessionPartType(part) {
  if (!part || typeof part !== "object") return "";
  return String(part.type || "").toLowerCase().replace(/_/g, "-");
}

function sessionNumericMs(value) {
  if (value === null || value === undefined || value === "") return null;
  const n = Number(value);
  return Number.isFinite(n) ? n : null;
}

function sessionCountLabel(value) {
  const n = sessionNumericMs(value);
  if (n === null) return "";
  const digits = String(Math.trunc(Math.abs(n)));
  const grouped = digits.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  return (n < 0 ? "-" : "") + grouped;
}

function sessionTokenUsageLabel(tokens) {
  if (!tokens || typeof tokens !== "object") return "";
  const cache = tokens.cache && typeof tokens.cache === "object" ? tokens.cache : {};
  const pick = (...vals) => {
    for (const v of vals) {
      const n = sessionNumericMs(v);
      if (n !== null) return n;
    }
    return null;
  };
  const parts = [];
  const add = (label, n) => {
    if (n !== null && n !== 0) parts.push(sessionCountLabel(n) + " " + label);
  };
  add("in", pick(tokens.input, tokens.input_tokens, tokens.inputTokens, tokens.prompt));
  add("out", pick(tokens.output, tokens.output_tokens, tokens.outputTokens, tokens.completion));
  add("reasoning", pick(tokens.reasoning, tokens.reasoning_tokens, tokens.reasoningTokens));
  add("cache read", pick(cache.read, cache.read_tokens, tokens.cacheRead));
  add("cache write", pick(cache.write, cache.write_tokens, tokens.cacheWrite));
  if (parts.length === 0) {
    const total = pick(tokens.total, tokens.total_tokens, tokens.totalTokens);
    if (total !== null && total !== 0) parts.push(sessionCountLabel(total) + " total");
  }
  return parts.join(" · ");
}

function sessionCostLabel(cost) {
  if (cost === null || cost === undefined || cost === "") return "";
  const n = sessionNumericMs(cost);
  if (n === null) return "";
  if (n === 0) return "$0";
  const fixed = n.toFixed(6).replace(/0+$/, "").replace(/\.$/, "");
  return "$" + fixed;
}

function sessionDurationLabel(ms) {
  const n = sessionNumericMs(ms);
  if (n === null || n < 0) return "";
  if (n < 1000) return Math.round(n) + "ms";
  const seconds = n / 1000;
  if (seconds < 60) return String(Math.round(seconds * 10) / 10) + "s";
  const minutes = Math.floor(seconds / 60);
  return minutes + "m " + Math.round(seconds - minutes * 60) + "s";
}

function sessionPartTimeValue(part, keys) {
  const t = part && part.time && typeof part.time === "object" ? part.time : {};
  for (const key of keys) {
    if (t[key] !== undefined) return t[key];
    if (part && part[key] !== undefined) return part[key];
  }
  return undefined;
}

function sessionPartStartMs(part) {
  return sessionNumericMs(sessionPartTimeValue(part, ["start", "created", "startedAt", "at"]));
}

function sessionPartEndMs(part) {
  return sessionNumericMs(sessionPartTimeValue(part, ["end", "completed", "finishedAt"]));
}

function sessionStepDurationMs(part, fallbackStartMs) {
  if (!part || typeof part !== "object") return null;
  const direct = sessionNumericMs(
    part.durationMs !== undefined ? part.durationMs
      : part.duration_ms !== undefined ? part.duration_ms
      : part.elapsedMs !== undefined ? part.elapsedMs
      : typeof part.duration === "number" ? part.duration
      : undefined
  );
  if (direct !== null) return direct;
  const start = sessionPartStartMs(part);
  const end = sessionPartEndMs(part);
  if (start !== null && end !== null && end >= start) return end - start;
  const fallback = sessionNumericMs(fallbackStartMs);
  if (fallback !== null && end !== null && end >= fallback) return end - fallback;
  return null;
}

function sessionErrorText(error) {
  if (error === null || error === undefined) return "";
  if (typeof error === "string") return error.trim();
  if (typeof error !== "object") return "";
  const data = error.data && typeof error.data === "object" ? error.data : {};
  const message = error.message || data.message || "";
  const name = error.name || error.type || "";
  const status =
    error.status !== undefined ? error.status
      : error.statusCode !== undefined ? error.statusCode
      : data.status !== undefined ? data.status
      : data.statusCode;
  let text = "";
  if (name && message && String(name) !== String(message)) {
    text = String(name) + ": " + String(message);
  } else {
    text = String(message || name || "");
  }
  if (status !== undefined && status !== null && status !== "") {
    text += " (" + String(status) + ")";
  }
  if (!text) {
    const body = data.responseBody || error.responseBody || data.body || error.body;
    if (typeof body === "string" && body.trim()) text = body.trim().slice(0, 240);
  }
  return text.trim();
}

function sessionModelRefValue(model) {
  if (model === null || model === undefined || model === "") return "";
  if (typeof model === "string") return model;
  try {
    return sessionModelRef({ model: model }, null) || "";
  } catch (e) {
    return "";
  }
}

function sessionStepMetaBits(part, context) {
  const bits = [];
  const agent =
    (part && (part.agent || part.mode)) || (context && context.agent) || "";
  if (agent) bits.push(String(agent));
  let modelRef = "";
  try {
    modelRef = sessionModelRef(part, null);
  } catch (e) {
    modelRef = "";
  }
  if (!modelRef && context) modelRef = context.modelRef || "";
  if (modelRef) bits.push(String(modelRef));
  return bits;
}

function sessionSnapshotIdOf(part) {
  if (!part || typeof part !== "object") return "";
  const snap = part.snapshot;
  if (typeof snap === "string") return snap;
  if (snap && typeof snap === "object") return String(snap.end || snap.start || "");
  return String(part.snapshotID || part.snapshotId || "");
}

function sessionShortId(id) {
  const s = String(id || "");
  return s.length > 20 ? s.slice(0, 20) + "…" : s;
}

function sessionStepSnapshotHtml(part) {
  const snapshotId = sessionSnapshotIdOf(part);
  if (!snapshotId) return "";
  return ' <span class="sv-step-snapshot" title="' + escapeHtml(snapshotId) +
    '">snapshot ' + escapeHtml(sessionShortId(snapshotId)) + "</span>";
}

function sessionStepStartHtml(part, context) {
  const p = part && typeof part === "object" ? part : {};
  const bits = sessionStepMetaBits(p, context);
  let html = '<div class="sv-step sv-step-start"><span class="sv-step-label">Step start</span>';
  if (bits.length > 0) {
    html += ' <span class="sv-step-meta">' + escapeHtml(bits.join(" · ")) + "</span>";
  }
  html += sessionStepSnapshotHtml(p);
  html += "</div>";
  return html;
}

function sessionStepFinishHtml(part, context) {
  const p = part && typeof part === "object" ? part : {};
  const bits = [];
  const reason = p.reason || p.finish || p.rawFinish || "";
  if (reason) bits.push(String(reason));
  const tokensLabel = sessionTokenUsageLabel(p.tokens);
  if (tokensLabel) bits.push(tokensLabel);
  const costLabel = sessionCostLabel(p.cost !== undefined ? p.cost : p.costUsd);
  if (costLabel) bits.push(costLabel);
  const durationMs =
    context && context.durationMs !== undefined && context.durationMs !== null
      ? sessionNumericMs(context.durationMs)
      : sessionStepDurationMs(p, null);
  const durationLabel = sessionDurationLabel(durationMs);
  if (durationLabel) bits.push(durationLabel);
  for (const bit of sessionStepMetaBits(p, context)) bits.push(bit);
  let html = '<div class="sv-step sv-step-finish"><span class="sv-step-label">Step finish</span>';
  if (bits.length > 0) {
    html += ' <span class="sv-step-meta">' + escapeHtml(bits.join(" · ")) + "</span>";
  }
  html += sessionStepSnapshotHtml(p);
  html += "</div>";
  return html;
}

// Consecutive tool parts (including step boundaries absorbed between them)
// render as one collapsed TUI-style group: the summary carries the category
// counts plus live running/error indicators, and expanding reveals each
// tool's existing rich disclosure body (diff/input/output/todo/child link/
// error) in order. Collapsed by default; capture/restoreOpenDetails keeps
// both the group and nested tool disclosures open across re-renders.
function sessionToolGroupHtml(group, context) {
  const parts = chatToolGroupParts(group);
  const summary = chatToolGroupSummary(group);
  const sig = chatToolGroupSignature(group);
  const summaryText = summary.text ||
    (summary.total + (summary.total === 1 ? " tool" : " tools"));
  const runningLabel = summary.running > 0
    ? summary.running + " running"
    : "";
  const errorLabel = summary.errors > 0
    ? summary.errors + (summary.errors === 1 ? " error" : " errors")
    : "";
  const ariaBits = [summaryText];
  if (runningLabel) ariaBits.push(runningLabel);
  if (errorLabel) ariaBits.push(errorLabel);
  const ariaLabel = "Tool run: " + ariaBits.join(" · ");
  const indicators =
    (runningLabel
      ? '<span class="sv-tool-group-running">' + escapeHtml(runningLabel) + "</span>"
      : "") +
    (errorLabel
      ? '<span class="sv-tool-group-error">' + escapeHtml(errorLabel) + "</span>"
      : "");
  const stepContext = context && typeof context === "object" ? context : {};
  let lastStepStartMs = sessionNumericMs(stepContext.lastStepStartMs);
  let bodyHtml = "";
  for (const part of parts) {
    const type = chatToolPartType(part);
    if (type === "tool") {
      bodyHtml += sessionToolHtml(part);
    } else if (type === "step-start") {
      bodyHtml += sessionStepStartHtml(part, stepContext);
      const startMs = sessionPartStartMs(part);
      if (startMs !== null) lastStepStartMs = startMs;
    } else if (type === "step-finish") {
      bodyHtml += sessionStepFinishHtml(part, {
        agent: stepContext.agent,
        modelRef: stepContext.modelRef,
        sessionId: stepContext.sessionId,
        durationMs: sessionStepDurationMs(part, lastStepStartMs),
      });
    }
  }
  return '<details class="sv-tool-group" data-group-sig="' + escapeHtml(sig) + '">' +
    '<summary class="sv-tool-group-header" role="button" aria-label="' +
      escapeHtml(ariaLabel) + '">' +
      '<span class="sv-tool-group-summary">' + escapeHtml(summaryText) + "</span>" +
      indicators +
    "</summary>" +
    '<div class="sv-tool-group-body">' + bodyHtml + "</div>" +
    "</details>";
}

function sessionChildIdCandidate(value, owning) {
  if (typeof value !== "string") return "";
  const v = value.trim();
  if (!v || v === owning) return "";
  return v;
}

function sessionSubtaskChildId(part, owningSessionId) {
  if (!part || typeof part !== "object") return "";
  const owning = String(owningSessionId || part.sessionID || "");
  const directKeys = [
    "childSessionID", "childSessionId", "child_session_id",
    "subtaskSessionID", "subtaskSessionId", "subtask_session_id",
    "delegateSessionID", "delegateSessionId",
  ];
  for (const key of directKeys) {
    const found = sessionChildIdCandidate(part[key], owning);
    if (found) return found;
  }
  // task.ts stores the child as state.metadata.sessionId on the
  // spawning tool part; tolerant producers put the same fields on
  // the subtask part's own metadata. Bare part.sessionID is the
  // *owning* session (v1 partBase) and is deliberately not a child
  // candidate; camelCase sessionId only counts when it differs.
  const containers = [
    part.metadata,
    part.state && typeof part.state === "object" ? part.state.metadata : null,
    part.state && typeof part.state === "object" ? part.state : null,
  ];
  const metaKeys = [
    "childSessionID", "childSessionId", "child_session_id",
    "sessionId", "sessionID",
  ];
  for (const container of containers) {
    if (!container || typeof container !== "object") continue;
    for (const key of metaKeys) {
      const found = sessionChildIdCandidate(container[key], owning);
      if (found) return found;
    }
  }
  return sessionChildIdCandidate(part.sessionId, owning);
}

function sessionChildSessionLinkHtml(childSessionId, label) {
  const id = String(childSessionId || "").trim();
  if (!id) return "";
  return '<button type="button" class="sv-child-session-link sv-subtask-link" data-child-session-id="' +
    escapeHtml(id) + '" data-session-id="' + escapeHtml(id) + '">' +
    escapeHtml(label || "Jump into session") + "</button>";
}

function sessionSubtaskHtml(part, owningSessionId) {
  const p = part && typeof part === "object" ? part : {};
  const agent = p.agent || p.subagent_type || p.agentType || p.agentName || "";
  const description = p.description || p.title || p.name || "";
  const prompt = p.prompt || p.text || (typeof p.content === "string" ? p.content : "");
  let modelRef = "";
  try {
    modelRef = sessionModelRef(p, null) || sessionModelRefValue(p.model);
  } catch (e) {
    modelRef = "";
  }
  const childSessionId = sessionSubtaskChildId(p, owningSessionId);
  let html = '<div class="sv-subtask">';
  html += '<div class="sv-subtask-header"><span class="sv-subtask-icon">⑂</span> ' +
    '<span class="sv-subtask-label">Subtask</span>';
  if (agent) {
    html += ' <span class="badge sv-subtask-agent">' + escapeHtml(String(agent)) + "</span>";
  }
  if (modelRef) {
    html += ' <span class="sv-subtask-model">' + escapeHtml(String(modelRef)) + "</span>";
  }
  html += "</div>";
  if (description) {
    html += '<div class="sv-subtask-description">' + escapeHtml(String(description)) + "</div>";
  }
  if (prompt) {
    html += '<div class="sv-subtask-prompt sv-text">' + markdownLite(String(prompt)) + "</div>";
  }
  if (p.command) {
    html += '<div class="sv-subtask-command"><code>' + escapeHtml(String(p.command)) + "</code></div>";
  }
  if (childSessionId) {
    html += '<div class="sv-subtask-actions">' +
      sessionChildSessionLinkHtml(childSessionId) + "</div>";
  }
  html += "</div>";
  return html;
}

function sessionTodoStatusIcon(status) {
  const key = String(status || "").toLowerCase();
  if (key === "completed" || key === "done" || key === "complete") return "✓";
  if (key === "in_progress" || key === "inprogress" || key === "running") return "▶";
  if (key === "cancelled" || key === "canceled" || key === "error") return "✗";
  return "○";
}

function sessionTodoListHtml(todos) {
  if (!Array.isArray(todos) || todos.length === 0) return "";
  const items = [];
  let done = 0;
  for (const todo of todos) {
    let content = "";
    let status = "";
    let priority = "";
    if (typeof todo === "string") {
      content = todo;
    } else if (todo && typeof todo === "object") {
      content = todo.content || todo.text || todo.title || todo.name || "";
      status = todo.status || todo.state || "";
      priority = todo.priority || "";
    }
    if (!String(content).trim()) continue;
    const statusNorm = String(status || "pending").toLowerCase().replace(/[^a-z0-9-]/g, "") || "pending";
    if (statusNorm === "completed" || statusNorm === "done") done += 1;
    let item = '<li class="sv-todo sv-todo-' + escapeHtml(statusNorm) + '">' +
      '<span class="sv-todo-icon">' + escapeHtml(sessionTodoStatusIcon(status)) + "</span> " +
      '<span class="sv-todo-content">' + escapeHtml(String(content)) + "</span>";
    if (status) {
      item += ' <span class="sv-todo-status">' + escapeHtml(String(status)) + "</span>";
    }
    if (priority) {
      const prioNorm = String(priority).toLowerCase().replace(/[^a-z0-9-]/g, "");
      item += ' <span class="sv-todo-priority sv-todo-priority-' + escapeHtml(prioNorm) + '">' +
        escapeHtml(String(priority)) + "</span>";
    }
    item += "</li>";
    items.push(item);
  }
  if (items.length === 0) return "";
  return '<div class="sv-todo-wrap"><div class="sv-todos-label">Todos · ' +
    done + "/" + items.length + '</div><ul class="sv-todos">' + items.join("") + "</ul></div>";
}

function sessionTodoHtml(part) {
  const p = part && typeof part === "object" ? part : {};
  let todos = null;
  if (Array.isArray(p.todos)) todos = p.todos;
  else if (Array.isArray(p.todo)) todos = p.todo;
  else if (Array.isArray(p.items)) todos = p.items;
  else if (Array.isArray(p.content)) todos = p.content;
  else if (p.content || p.text || p.title) todos = [p];
  return sessionTodoListHtml(todos);
}

function sessionTodosFromToolPart(part, input, state) {
  const name = String((part && (part.name || part.tool)) || "")
    .toLowerCase()
    .replace(/[^a-z0-9]/g, "");
  if (name !== "todowrite" && name !== "todoread" && name !== "todo" && name !== "todos") {
    return null;
  }
  const candidates = [
    input && typeof input === "object" && !Array.isArray(input) ? input.todos : null,
    Array.isArray(input) ? input : null,
    state && state.metadata && typeof state.metadata === "object" ? state.metadata.todos : null,
    part && part.metadata && typeof part.metadata === "object" ? part.metadata.todos : null,
  ];
  for (const candidate of candidates) {
    if (Array.isArray(candidate)) return candidate;
  }
  const outputText = typeof sessionToolOutputText === "function"
    ? sessionToolOutputText(state || {})
    : "";
  const trimmed = String(outputText || "").trim();
  if (trimmed.startsWith("{") || trimmed.startsWith("[")) {
    try {
      const parsed = JSON.parse(trimmed);
      if (parsed && Array.isArray(parsed.todos)) return parsed.todos;
      if (Array.isArray(parsed)) return parsed;
    } catch (e) { /* not JSON: not a todo list we can render */ }
  }
  return null;
}

function sessionCompactionHtml(part) {
  const p = part && typeof part === "object" ? part : {};
  const bits = [];
  if (p.status) bits.push(String(p.status));
  const reason = p.reason || (p.auto === true ? "auto" : p.auto === false ? "manual" : "");
  if (reason) bits.push(String(reason));
  if (p.overflow) bits.push("overflow");
  const modelRef = sessionModelRefValue(p.model) || (() => {
    try { return sessionModelRef(p, null); } catch (e) { return ""; }
  })();
  if (modelRef) bits.push(String(modelRef));
  const tokensLabel = sessionTokenUsageLabel(p.tokens);
  if (tokensLabel) bits.push(tokensLabel);
  const costLabel = sessionCostLabel(p.cost);
  if (costLabel) bits.push(costLabel);
  const errText = sessionErrorText(p.error);
  if (errText) bits.push(errText);
  let html = '<div class="sv-compaction"><span class="sv-compaction-label">Compaction</span>';
  if (bits.length > 0) {
    html += ' <span class="sv-compaction-meta">' + escapeHtml(bits.join(" · ")) + "</span>";
  }
  html += "</div>";
  const summary = p.summary || (typeof p.text === "string" && p.type === "compaction" ? p.text : "");
  if (summary) {
    html += '<div class="sv-compaction-summary">' + markdownLite(String(summary)) + "</div>";
  }
  return html;
}

function sessionSnapshotHtml(part) {
  const p = part && typeof part === "object" ? part : {};
  const snapshotId = sessionSnapshotIdOf(p);
  let files = null;
  if (Array.isArray(p.files)) files = p.files;
  else if (p.snapshot && typeof p.snapshot === "object" && Array.isArray(p.snapshot.files)) {
    files = p.snapshot.files;
  }
  if (!snapshotId && (!files || files.length === 0)) return "";
  let html = '<div class="sv-snapshot"><span class="sv-snapshot-label">Snapshot</span>';
  if (snapshotId) {
    html += ' <code class="sv-snapshot-id" title="' + escapeHtml(snapshotId) + '">' +
      escapeHtml(sessionShortId(snapshotId)) + "</code>";
  }
  if (files && files.length > 0) {
    html += ' <span class="sv-snapshot-files">' +
      escapeHtml(files.length + (files.length === 1 ? " file: " : " files: ") + files.join(", ")) +
      "</span>";
  }
  html += "</div>";
  return html;
}

function sessionPatchHtml(part) {
  const p = part && typeof part === "object" ? part : {};
  const hash = String(p.hash || "");
  const files = Array.isArray(p.files) ? p.files : [];
  if (!hash && files.length === 0) return "";
  let html = '<div class="sv-patch"><span class="sv-patch-label">Patch</span>';
  if (hash) {
    html += ' <code class="sv-patch-hash">' + escapeHtml(hash) + "</code>";
  }
  if (files.length > 0) {
    html += ' <span class="sv-patch-files">' +
      escapeHtml(files.length + (files.length === 1 ? " file: " : " files: ") + files.join(", ")) +
      "</span>";
  }
  html += "</div>";
  return html;
}

function sessionRetryHtml(part) {
  const p = part && typeof part === "object" ? part : {};
  const attempt = sessionNumericMs(p.attempt);
  const bits = [];
  const errText = sessionErrorText(p.error) || sessionErrorText(p.message);
  if (errText) bits.push(errText);
  const retryAfterRaw =
    p.retryAfterMs !== undefined ? p.retryAfterMs
      : p.error && typeof p.error === "object" ? p.error.retryAfterMs
      : undefined;
  const retryAfterLabel = sessionDurationLabel(retryAfterRaw);
  if (retryAfterLabel) bits.push("retry in " + retryAfterLabel);
  let html = '<div class="sv-retry"><span class="sv-retry-label">Retry' +
    (attempt !== null ? " attempt " + attempt : "") + "</span>";
  if (bits.length > 0) {
    html += ' <span class="sv-retry-meta">' + escapeHtml(bits.join(" · ")) + "</span>";
  }
  html += "</div>";
  return html;
}

function sessionAgentSwitchHtml(part) {
  const p = part && typeof part === "object" ? part : {};
  const type = sessionPartType(p);
  const agent = p.agent || p.name || p.agentName || "";
  const previous = p.previous || p.from || p.prev || "";
  const main = previous && agent ? String(previous) + " → " + String(agent) : String(agent || previous || "");
  if (!main) return "";
  const label = type === "agent-switched" ? "Agent switched" : "Agent";
  return '<div class="sv-agent-switch"><span class="sv-agent-switch-label">' +
    escapeHtml(label) + '</span> <span class="sv-agent-switch-name">' +
    escapeHtml(main) + "</span></div>";
}

function sessionModelSwitchHtml(part) {
  const p = part && typeof part === "object" ? part : {};
  const model = sessionModelRefValue(p.model) || sessionModelRefValue(p.modelID);
  const previous = sessionModelRefValue(p.previous) || sessionModelRefValue(p.from);
  const main = previous && model ? previous + " → " + model : model || previous;
  if (!main) return "";
  return '<div class="sv-model-switch"><span class="sv-model-switch-label">Model switched</span> ' +
    '<span class="sv-model-switch-name">' + escapeHtml(main) + "</span></div>";
}

function sessionUnknownPartHtml(part, partType) {
  const p = part && typeof part === "object" ? part : {};
  const label = String(partType || sessionPartType(p) || "part");
  const skip = new Set([
    "type", "id", "sessionID", "sessionId", "messageID", "messageId",
    "callID", "callId",
  ]);
  const picked = [];
  for (const key of Object.keys(p)) {
    if (skip.has(key)) continue;
    const v = p[key];
    if (typeof v === "string" && v.trim()) {
      picked.push(key + ": " + (v.length > 240 ? v.slice(0, 240) + "…" : v));
    } else if (typeof v === "number" || typeof v === "boolean") {
      picked.push(key + ": " + String(v));
    }
  }
  const body = picked.length > 0
    ? picked.map((line) => '<div class="sv-unknown-field">' + escapeHtml(line) + "</div>").join("")
    : '<div class="sv-unknown-empty">No readable fields</div>';
  return '<details class="sv-unknown"><summary><span class="sv-unknown-label">' +
    escapeHtml(label) + '</span></summary><div class="sv-unknown-body">' + body + "</div></details>";
}

function parseBackgroundResultAttrs(attrText) {
  const attrs = {};
  const re = /([a-zA-Z0-9_-]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))/g;
  let m;
  while ((m = re.exec(String(attrText || "")))) {
    attrs[String(m[1] || "").toLowerCase()] = m[2] !== undefined ? m[2] : m[3] !== undefined ? m[3] : m[4];
  }
  return attrs;
}

function sessionSyntheticNoticeHtml(msg, key) {
  const text = sessionTextOf(msg).trim();
  if (!text) return "";
  const match = /<background-result\b([^>]*)>([\s\S]*?)(?:<\/background-result>|$)/i.exec(text);
  let kind = "synthetic";
  let attrs = {};
  let body = text;
  if (match) {
    attrs = parseBackgroundResultAttrs(match[1]);
    body = String(match[2] || "").trim();
    if (attrs.kind) kind = attrs.kind;
  }
  const kindLabel = sessionPartType({ type: kind });
  const label = kindLabel === "shell"
    ? "Background shell"
    : kindLabel === "subagent"
      ? "Subagent"
      : "Background result";
  let html = '<div class="sv-notice sv-notice-synthetic' + msgEnter(key) + '" data-notice-kind="synthetic" data-synthetic-kind="' +
    escapeHtml(kindLabel) + '"><span class="sv-notice-label">' + escapeHtml(label) + "</span>";
  const agent = attrs.agent || msg.agent || "";
  if (agent) {
    html += ' <span class="sv-notice-name">' + escapeHtml(agent) + "</span>";
  }
  const description = attrs.description || msg.description || "";
  if (description) {
    html += ' <span class="sv-notice-desc">' + escapeHtml(description) + "</span>";
  }
  if (attrs.state) {
    html += ' <span class="sv-notice-meta">' + escapeHtml(attrs.state) + "</span>";
  }
  if (attrs.command) {
    html += ' <code class="sv-notice-command">' + escapeHtml(attrs.command) + "</code>";
  }
  if (body) {
    html += '<div class="sv-notice-body">' + escapeHtml(body) + "</div>";
  }
  html += "</div>";
  return html;
}

function sessionNoticeHtml(kind, label, text, key, extra) {
  let html = '<div class="sv-notice' + msgEnter(key) + '" data-notice-kind="' + escapeHtml(kind) +
    '"><span class="sv-notice-label">' + escapeHtml(label) + "</span>";
  if (extra) {
    html += ' <span class="sv-notice-name">' + escapeHtml(extra) + "</span>";
  }
  if (text) {
    html += ' <span class="sv-notice-text">' + escapeHtml(text) + "</span>";
  }
  html += "</div>";
  return html;
}

function sessionShellMessageHtml(msg, key) {
  const command = msg.command || msg.cmd || "";
  const output = msg.output || msg.result || sessionTextOf(msg) || "";
  const shellStatus = String(msg.shell_status || msg.status || "");
  const exitCode = msg.exit_code !== undefined ? msg.exit_code : msg.exit;
  const error = msg.error ? String(msg.error) : "";
  let html = '<div class="sv-shell' + msgEnter(key) + '" data-notice-kind="shell">' +
    '<span class="sv-notice-label">Shell</span>';
  if (shellStatus) {
    html += '<span class="sv-shell-status">' + escapeHtml(shellStatus) + "</span>";
  }
  if (exitCode !== undefined && exitCode !== null && exitCode !== "") {
    html += '<span class="sv-shell-exit">exit ' + escapeHtml(String(exitCode)) + "</span>";
  }
  if (command) {
    html += '<div class="sv-shell-command"><code>' + escapeHtml(command) + "</code></div>";
  }
  if (output) {
    html += '<pre class="sv-shell-output">' + escapeHtml(output) + "</pre>";
  }
  if (error) {
    html += '<div class="sv-shell-error">' + escapeHtml(error) + "</div>";
  }
  html += "</div>";
  return html;
}

function sessionMessageKey(msg) {
  if (msg && msg.id) return "s:" + msg.id;
  const kind = String((msg && (msg.type || msg.role)) || "").toLowerCase();
  const created = msg && msg.time ? msg.time.created : msg && msg.created_at;
  return "s:" + kind + ":" + (created || "") + ":" + chatSigOf(sessionTextOf(msg));
}

function sessionMessageElement(msg, effectiveCard, alreadyVisibleUserTexts) {
  if (!msg) return null;
  const kind = sessionMessageKind(msg);
  // Terminal "idle" markers are session plumbing, not conversation.
  if (kind === "idle") return null;
  const key = sessionMessageKey(msg);
  let html = "";
  let copyText = sessionTextOf(msg);
  let userSystemContext = "";
  if (kind === "user") {
    const parsedPrompt = parseCoordinatorUserPrompt(sessionTextOf(msg));
    const text = parsedPrompt.userText;
    userSystemContext = parsedPrompt.systemContext;
    copyText = text;
    // A message whose text is already on screen as an optimistic bubble
    // must not fade in again when its durable echo replaces it.
    const normalizedText = normalizeChatMatchText(text);
    const alreadyVisible =
      !!normalizedText &&
      (alreadyVisibleUserTexts || []).some((seen) => normalizedText.includes(seen));
    if (alreadyVisible) seenMsgIds.add(key);
    html = '<div class="sv-user' + (alreadyVisible ? "" : msgEnter(key)) + '"><div class="sv-user-bubble"><div class="chat-message-role">User</div><div class="sv-text">' +
      markdownLite(text) + "</div>";
    const files = sessionFileParts(msg);
    if (files.length > 0) {
      html += '<div class="sv-user-files">' + sessionFilesHtml(files) + "</div>";
    }
    // Non-text content parts on v1-shaped user messages (subtask
    // delegations, agent mentions) render like their assistant-side
    // counterparts instead of being dropped with the text join.
    if (Array.isArray(msg.content)) {
      for (const part of msg.content) {
        if (!part || typeof part !== "object") continue;
        const userPartType = sessionPartType(part);
        if (userPartType === "subtask") {
          html += sessionSubtaskHtml(part, msg.sessionID || msg.sessionId || part.sessionID || "");
        } else if (userPartType === "agent" || userPartType === "agent-switched") {
          html += sessionAgentSwitchHtml(part);
        }
      }
    }
    if (Array.isArray(msg.agents)) {
      for (const agentRef of msg.agents) {
        const agentName =
          typeof agentRef === "string"
            ? agentRef
            : (agentRef && (agentRef.name || agentRef.agent)) || "";
        if (agentName) {
          html += sessionAgentSwitchHtml({ type: "agent", name: String(agentName) });
        }
      }
    }
    const meta = sessionMetaSpan("sv-meta-agent", sessionAgentLabel(msg)) +
      sessionMetaSpan("sv-meta-model", sessionModelRef(msg, effectiveCard)) +
      sessionMetaSpan("sv-meta-time", sessionTimeLabel(msg)) +
      sessionMetaSpan("sv-meta-usage", sessionUsageLabel(msg));
    if (meta) html += '<div class="sv-meta sv-meta-user">' + meta + "</div>";
    html += "</div>";
    if (userSystemContext) {
      html += systemContextNoteHtml(userSystemContext);
    }
    html += "</div>";
  } else if (kind === "assistant") {
    html = '<div class="sv-assistant' + msgEnter(key) + '">';
    html += '<div class="chat-message-role">' +
      escapeHtml(sessionAgentLabel(msg) || "Assistant") + "</div>";
    const meta = sessionMetaSpan("sv-meta-agent", sessionAgentLabel(msg)) +
      sessionMetaSpan("sv-meta-model", sessionModelRef(msg, effectiveCard)) +
      sessionMetaSpan("sv-meta-time", sessionTimeLabel(msg)) +
      sessionMetaSpan("sv-meta-usage", sessionUsageLabel(msg));
    if (meta) html += '<div class="sv-meta">' + meta + "</div>";
    const agent = sessionAgentLabel(msg) || "";
    const modelRef = sessionModelRef(msg, effectiveCard);
    const stepContext = {
      agent: agent,
      modelRef: modelRef,
      sessionId: msg.sessionID || msg.sessionId || "",
    };
    let lastStepStartMs = null;
    let hadStepFinishPart = false;
    const contentParts = Array.isArray(msg.content) ? msg.content
      : Array.isArray(msg.parts) ? msg.parts : null;
    if (contentParts) {
      for (const item of chatToolGroupItems(contentParts)) {
        if (item.kind === "group") {
          html += sessionToolGroupHtml(item, {
            agent: stepContext.agent,
            modelRef: stepContext.modelRef,
            sessionId: stepContext.sessionId,
            lastStepStartMs: lastStepStartMs,
          });
          for (const groupPart of item.parts) {
            const groupType = chatToolPartType(groupPart);
            if (groupType === "step-start") {
              const groupStartMs = sessionPartStartMs(groupPart);
              if (groupStartMs !== null) lastStepStartMs = groupStartMs;
            } else if (groupType === "step-finish") {
              hadStepFinishPart = true;
            }
          }
          continue;
        }
        const part = item.part;
        if (typeof part === "string") {
          html += '<div class="sv-text">' + markdownLite(stripBoardActionsBlocks(part)) + "</div>";
          continue;
        }
        if (!part || typeof part !== "object") continue;
        const partType = sessionPartType(part);
        if (partType === "text") {
          html += '<div class="sv-text">' + markdownLite(stripBoardActionsBlocks(part.text || part.content || "")) + "</div>";
        } else if (partType === "reasoning") {
          html += sessionReasoningHtml(part);
        } else if (partType === "tool") {
          html += sessionToolHtml(part);
        } else if (partType === "diff") {
          html += sessionDiffHtml(part);
        } else if (partType === "file") {
          html += sessionFilesHtml([part]);
        } else if (partType === "step-start") {
          html += sessionStepStartHtml(part, stepContext);
          const stepStartMs = sessionPartStartMs(part);
          if (stepStartMs !== null) lastStepStartMs = stepStartMs;
        } else if (partType === "step-finish") {
          hadStepFinishPart = true;
          html += sessionStepFinishHtml(part, {
            agent: stepContext.agent,
            modelRef: stepContext.modelRef,
            sessionId: stepContext.sessionId,
            durationMs: sessionStepDurationMs(part, lastStepStartMs),
          });
        } else if (partType === "subtask") {
          html += sessionSubtaskHtml(
            part,
            msg.sessionID || msg.sessionId || stepContext.sessionId || part.sessionID || ""
          );
        } else if (partType === "todo") {
          html += sessionTodoHtml(part);
        } else if (partType === "compaction") {
          html += sessionCompactionHtml(part);
        } else if (partType === "snapshot") {
          html += sessionSnapshotHtml(part);
        } else if (partType === "patch") {
          html += sessionPatchHtml(part);
        } else if (partType === "retry") {
          html += sessionRetryHtml(part);
        } else if (partType === "agent" || partType === "agent-switched") {
          html += sessionAgentSwitchHtml(part);
        } else if (partType === "model-switched") {
          html += sessionModelSwitchHtml(part);
        } else if (!partType && typeof part.text === "string" && part.text) {
          // Only untyped legacy content parts fall back to text; a part
          // with an unknown/future type stays labelled and collapsed.
          html += '<div class="sv-text">' + markdownLite(stripBoardActionsBlocks(part.text)) + "</div>";
        } else if (!partType && typeof part.content === "string" && part.content) {
          html += '<div class="sv-text">' + markdownLite(stripBoardActionsBlocks(part.content)) + "</div>";
        } else {
          // Genuinely unknown/future part types degrade to a
          // labelled collapsed block with readable scalar fields —
          // never a raw JSON dump by default.
          html += sessionUnknownPartHtml(part, partType);
        }
      }
    } else {
      const text = sessionTextOf(msg);
      if (text) html += '<div class="sv-text">' + markdownLite(stripBoardActionsBlocks(text)) + "</div>";
    }
    if (msg.error) {
      const errText = sessionErrorText(msg.error);
      if (errText) {
        html += '<div class="sv-message-error"><span class="sv-message-error-label">Error</span> ' +
          escapeHtml(errText) + "</div>";
      }
    }
    // v2 assistant messages carry the step summary at message level
    // (finish/cost/tokens + time.created/completed) instead of a
    // step-finish part; render it compactly when no part did.
    if (
      !hadStepFinishPart &&
      (msg.tokens !== undefined || msg.cost !== undefined || msg.finish || msg.rawFinish)
    ) {
      html += sessionStepFinishHtml(
        {
          type: "step-finish",
          reason: msg.finish || msg.rawFinish || "",
          cost: msg.cost,
          tokens: msg.tokens,
          time: msg.time,
        },
        {
          agent: stepContext.agent,
          modelRef: stepContext.modelRef,
          sessionId: stepContext.sessionId,
          durationMs: sessionStepDurationMs({ time: msg.time }, null),
        }
      );
    }
    if (msg.retry) {
      html += sessionRetryHtml(msg.retry);
    }
    if (msg.snapshot) {
      html += sessionSnapshotHtml({ snapshot: msg.snapshot });
    }
    html += "</div>";
  } else if (kind === "compaction") {
    html = '<div class="sv-compaction-wrap' + msgEnter(key) + '">' +
      sessionCompactionHtml(msg) + "</div>";
  } else if (kind === "agent-switched") {
    html = '<div class="sv-agent-switch-wrap' + msgEnter(key) + '">' +
      sessionAgentSwitchHtml(msg) + "</div>";
  } else if (kind === "model-switched") {
    html = '<div class="sv-model-switch-wrap' + msgEnter(key) + '">' +
      sessionModelSwitchHtml(msg) + "</div>";
  } else if (kind === "synthetic") {
    html = sessionSyntheticNoticeHtml(msg, key);
    if (!html) return null;
  } else if (kind === "system") {
    const text = sessionTextOf(msg) || (typeof msg.description === "string" ? msg.description : "");
    if (!text.trim()) return null;
    html = sessionNoticeHtml("system", "System", text, key);
  } else if (kind === "shell") {
    html = sessionShellMessageHtml(msg, key);
  } else if (kind === "skill") {
    const name = msg.name || msg.skill || msg.skillName || "";
    const text = sessionTextOf(msg);
    html = sessionNoticeHtml("skill", "Skill", text, key, name);
  } else if (kind === "location-switched") {
    const directory = msg.directory || msg.path || msg.location || sessionTextOf(msg) || "";
    html = sessionNoticeHtml("location-switched", "Location switched", directory, key);
  } else {
    const label = kind || "message";
    const otherText = sessionTextOf(msg);
    html = '<div class="sv-system' + msgEnter(key) + '">' + escapeHtml(label) +
      (otherText ? " — " + escapeHtml(otherText) : "") + "</div>";
  }
  const holder = document.createElement("div");
  holder.innerHTML = html;
  const el = holder.firstElementChild;
  if (!el) return null;
  el.dataset.chatKey = key;
  el.dataset.chatSig = sessionMessageSignature(msg);
  if (kind === "assistant") {
    const footerParts = turnFooterParts(msg).parts;
    if (footerParts.length > 0) {
      const footer = document.createElement("div");
      footer.className = "sv-turn-footer";
      footer.textContent = footerParts.join(" · ");
      el.appendChild(footer);
    }
  }
  if (kind === "user") {
    // Edit/retry of own user messages (both surfaces render user
    // messages through here; the open surface decides the target).
    const text = parseCoordinatorUserPrompt(sessionTextOf(msg)).userText;
    const inSession = !($("session-viewer") && $("session-viewer").hidden);
    const surface = inSession ? "session" : "coordinator";
    const actions = document.createElement("div");
    actions.className = "sv-user-actions";
    const editBtn = document.createElement("button");
    editBtn.type = "button";
    editBtn.className = (surface === "session" ? "session-chat-edit-btn" : "coordinator-chat-edit-btn") + " chat-message-edit-btn";
    editBtn.textContent = "Edit";
    editBtn.addEventListener("click", () => editChatMessage(surface, text));
    actions.appendChild(editBtn);
    const retryBtn = document.createElement("button");
    retryBtn.type = "button";
    retryBtn.className = (surface === "session" ? "session-chat-retry-btn" : "coordinator-chat-retry-btn") + " chat-message-retry-btn";
    retryBtn.textContent = "Retry";
    retryBtn.addEventListener("click", () => {
      if (surface === "session") retrySessionChatMessage(text);
      else resendChatMessage(text);
    });
    actions.appendChild(retryBtn);
    el.appendChild(actions);
  }
  if (copyText) el.appendChild(chatCopyButton(copyText));
  if (kind === "user" || kind === "assistant") {
    const msgId = msg.id != null ? String(msg.id).trim() : "";
    if (msgId) {
      const inSession = !($("session-viewer") && $("session-viewer").hidden);
      const surface = inSession ? "session" : "coordinator";
      const actionsEl = chatMessageActions(msgId, surface);
      if (actionsEl) el.appendChild(actionsEl);
    }
  }
  decorateCodeBlocks(el);
  return el;
}

// Incremental transcript state (parity 3/6): signatures/keys of the last
// render per surface, so a poll can tell unchanged messages from new or
// changed ones and patch only those (patchChatMessageList does the DOM
// reconciliation; capture/restoreOpenDetails keeps expanded tool/reasoning
// <details> open across a refresh).
const sessionTranscriptState = { signatures: new Map(), keys: [] };
const coordinatorChatState = { signatures: new Map(), keys: [] };

function sessionMessageSignature(msg) {
  const base = chatSigOf(msg);
  if (!msg || typeof msg !== "object") return base;
  const contentParts = Array.isArray(msg.content) ? msg.content
    : Array.isArray(msg.parts) ? msg.parts : null;
  if (!contentParts) return base;
  const groupSigs = [];
  for (const item of chatToolGroupItems(contentParts)) {
    if (item.kind === "group") groupSigs.push(chatToolGroupSignature(item));
  }
  if (groupSigs.length === 0) return base;
  return base + ":" + chatSigOf(groupSigs.join("\n"));
}

function sessionMessageHtml(msg, effectiveCard) {
  const el = sessionMessageElement(msg, effectiveCard || currentCard);
  return el ? el.outerHTML : "";
}

// Child-session navigation (webui parity): subtask/task parts carry
// a child session id; clicking through swaps the card-session
// transcript to that child (rendered through the same incremental
// patcher, so capture/restore, patching and scroll behaviour are
// unchanged) and a nav bar offers the way back. While a child is
// viewed the composer is disabled — it posts to the card's own
// session, not the child.
let viewedSessionId = null;
let viewedSessionCardId = null;
let viewedSessionDescriptor = null;
const sessionViewStack = [];

function resetSessionViewNavigation() {
  viewedSessionId = null;
  viewedSessionCardId = null;
  viewedSessionDescriptor = null;
  sessionViewStack.length = 0;
  updateSessionViewNav();
}

function currentSessionViewId() {
  return (
    viewedSessionId ||
    (currentCard && currentCard.session_id ? String(currentCard.session_id) : "") ||
    ""
  );
}

function updateSessionViewNav() {
  const viewingChildId = viewedSessionId;
  const viewingKind =
    viewingChildId &&
    viewedSessionDescriptor &&
    viewedSessionDescriptor.sessionId === String(viewingChildId)
      ? viewedSessionDescriptor.kind
      : "";
  const nav = $("session-viewer-nav");
  const backBtn = $("session-viewer-back-btn");
  const navTitle = $("session-viewer-nav-title");
  const viewer = $("session-viewer");
  if (nav) nav.hidden = !viewingChildId;
  if (backBtn) backBtn.disabled = sessionViewStack.length === 0 && !viewingChildId;
  if (navTitle) {
    navTitle.textContent = viewingChildId
      ? viewingKind === "reviewer"
        ? "Reviewer session " + viewingChildId + " (read-only)"
        : "Viewing child session " + viewingChildId
      : "";
  }
  if (viewer && viewer.classList) {
    viewer.classList.toggle("viewing-child-session", !!viewingChildId);
  }
  const inputEl = $("session-chat-input");
  if (inputEl) {
    inputEl.disabled = !!viewingChildId;
    inputEl.placeholder = viewingChildId
      ? viewingKind === "reviewer"
        ? "Read-only reviewer session — the reviewer cannot be messaged from here…"
        : "You are viewing a child session — go back to message the card session…"
      : "Message the session...";
  }
  applyChatShellModeUi("session");
  if (typeof updateSessionComposerState === "function") {
    updateSessionComposerState();
  }
}

// Header descriptor for a standalone session view. An explicit options
// object (e.g. the reviewer jump) wins; a plain refresh of the session
// already on screen keeps its descriptor; anything else is a generic
// subagent view.
function sessionViewDescriptor(sessionId, options) {
  const opts = options && typeof options === "object" ? options : null;
  if (opts) {
    return {
      sessionId,
      title: opts.title || "Subagent session",
      meta: opts.meta || "",
      kind: opts.kind || "",
      unavailableMessage: opts.unavailableMessage || "",
    };
  }
  if (
    viewedSessionDescriptor &&
    viewedSessionDescriptor.sessionId === sessionId &&
    !viewedSessionCardId
  ) {
    return viewedSessionDescriptor;
  }
  return {
    sessionId,
    title: "Subagent session",
    meta: "",
    kind: "",
    unavailableMessage: "",
  };
}

// Generic session opener (no card required): a coordinator-spawned
// subagent has no board card, so jumping into it opens the shared
// session viewer (#session-viewer) by session id alone via
// /api/session/{id}/messages. Coordinator-chat state is untouched, so
// closing/backing out returns to the preserved coordinator transcript.
async function openSessionById(sessionId, options) {
  const target = String(sessionId || "").trim();
  if (!target) return null;
  const viewer = $("session-viewer");
  if (!viewer) return null;
  const opts = options && typeof options === "object" ? options : {};
  const descriptor = sessionViewDescriptor(target, opts);
  const from = currentSessionViewId();
  const existingTab = findStandaloneChatTabBySessionId(target);
  const opened = openChatTab({
    id: existingTab ? existingTab.id : chatTabIdForSession(target),
    kind: "session",
    standalone: true,
    cardId: existingTab && existingTab.cardId ? existingTab.cardId : "",
    card: existingTab && existingTab.card ? existingTab.card : (opts.card || null),
    sessionId: target,
    viewedSessionId: target,
    viewedSessionCardId: existingTab ? existingTab.viewedSessionCardId : null,
    viewedSessionDescriptor: descriptor,
    viewStack:
      existingTab && Array.isArray(existingTab.viewStack)
        ? existingTab.viewStack
        : [],
    ticket_key: opts.ticketKey || (existingTab && existingTab.ticket_key) || "",
    title: opts.tabTitle || descriptor.title || "Subagent session",
    closable: true,
  });
  viewedSessionDescriptor = descriptor;
  stopSessionViewerAutoRefresh();
  resetChatStreamCaches("session");
  // Leaving the card transcript for a standalone session: no optimistic
  // bubble from the card chat may remain in the shared body.
  clearSessionChatOptimistic();
  const loadGeneration = ++sessionLoadGeneration;
  sessionLoadPendingGeneration = loadGeneration;
  if (from && from !== target) sessionViewStack.push(from);
  viewedSessionId = target;
  viewedSessionCardId = existingTab ? existingTab.viewedSessionCardId : null;
  // Re-key the live-stream reducer to the standalone session so its
  // per-session seq starts fresh (no stale lastSeq/versions from the
  // previous session drops seq 1 as duplicate).
  sessionStreamState = chatStreamStateForSession(sessionStreamState, target);
  if (opened) {
    opened.sessionId = target;
    opened.viewedSessionId = target;
    opened.viewedSessionCardId = viewedSessionCardId;
    opened.viewedSessionDescriptor = descriptor;
    opened.messages = sessionTranscriptMessages;
    opened.streamState = sessionStreamState;
  }
  const sessionIdEl = $("session-viewer-session-id");
  if (sessionIdEl) sessionIdEl.textContent = target;
  const titleEl = $("session-viewer-title");
  if (titleEl) titleEl.textContent = descriptor.title;
  const agentModelEl = $("session-viewer-agent-model");
  if (agentModelEl) agentModelEl.textContent = descriptor.meta;
  updateSessionViewNav();
  const bodyEl = $("session-viewer-body") || viewer;
  bindLoadOlderOnScroll(bodyEl, loadOlderSessionTranscript);
  const sessionMessagesUrl = `/api/session/${encodeURIComponent(target)}/messages`;
  const streamWatermark = captureChatStreamWatermark(
    sessionTranscriptMessages,
    sessionStreamState
  );
  try {
    const data = await fetchJson(sessionMessagesUrl);
    if (loadGeneration !== sessionLoadGeneration) return opened;
    const messages = Array.isArray(data) ? data : asArray(data, ["messages", "data"]);
    const arrivals = mergeChatLiveArrivals(
      messages,
      sessionTranscriptMessages,
      streamWatermark,
      sessionStreamState
    );
    sessionTranscriptMessages = messages;
    sessionChatNextCursor = chatPageNextCursor(data);
    sessionChatCursorUrl = sessionMessagesUrl;
    renderSessionTranscript(sessionTranscriptMessages, bodyEl, null);
    sessionStreamState = resyncChatStreamAfterLoad(
      sessionStreamState,
      streamWatermark,
      arrivals
    );
  } catch (e) {
    if (loadGeneration !== sessionLoadGeneration) return opened;
    if (descriptor.unavailableMessage) {
      renderSessionMessagesError(bodyEl, descriptor.unavailableMessage);
      const statusEl = $("session-viewer-status");
      if (statusEl) statusEl.textContent = "Reviewer session unavailable";
      setMessage(descriptor.unavailableMessage);
    } else {
      renderSessionMessagesError(bodyEl, e.message);
      setMessage("Failed to load session messages: " + e.message);
    }
  }
  updateSessionViewNav();
  syncActiveChatTabState();
  if (bodyEl) bodyEl.scrollTop = 0;
  if (sessionLoadPendingGeneration === loadGeneration) {
    sessionLoadPendingGeneration = 0;
  }
  return opened;
}

async function openReviewerSessionChat(card) {
  const seed = card || currentCard;
  if (!seed || !seed.id) {
    setMessage("No reviewer session is available for this card.");
    return;
  }
  let fresh = seed;
  try {
    const fetched = await fetchJson(`/api/cards/${seed.id}`);
    if (fetched && fetched.id) fresh = fetched;
  } catch (e) { /* fall back to the card we were given */ }
  currentCard = fresh;
  currentCardKind = cardKindOf(fresh);
  updateDrawerReviewRow(fresh);
  const sessionId = reviewerSessionId(fresh);
  if (!sessionId) {
    setMessage("No reviewer session is available for this card yet.");
    return;
  }
  await openSessionById(sessionId, {
    title: "Reviewer session",
    meta: reviewerSessionMeta(fresh),
    kind: "reviewer",
    ticketKey: fresh.ticket_key || "",
    tabTitle: fresh.title ? "Reviewer · " + fresh.title : "Reviewer session",
    card: fresh,
    unavailableMessage:
      "Reviewer session unavailable — reviewer session not found or expired (it may have been removed). The card still holds the latest review verdict and comments.",
  });
}

async function loadSessionInfo() {
  const panel = $("session-viewer-session-info");
  const titleEl = $("session-info-title");
  const agentEl = $("session-info-agent");
  const modelEl = $("session-info-model");
  const createdEl = $("session-info-created");
  const updatedEl = $("session-info-updated");
  if (panel) panel.hidden = false;
  const sessionId = String(currentSessionViewId() || "").trim();
  const activeCard = activeSessionChatCard() || currentCard;
  const cardId = String((activeCard && activeCard.id) || lastSessionCardId || "").trim();
  if (!sessionId && !cardId) {
    if (titleEl) titleEl.textContent = "No session selected.";
    if (agentEl) agentEl.textContent = "";
    if (modelEl) modelEl.textContent = "";
    if (createdEl) createdEl.textContent = "";
    if (updatedEl) updatedEl.textContent = "";
    return null;
  }
  if (titleEl) titleEl.textContent = "Loading session info…";
  if (agentEl) agentEl.textContent = "";
  if (modelEl) modelEl.textContent = "";
  if (createdEl) createdEl.textContent = "";
  if (updatedEl) updatedEl.textContent = "";
  const url = cardId
    ? `/api/cards/${encodeURIComponent(cardId)}/session-info` +
      (sessionId ? `?session_id=${encodeURIComponent(sessionId)}` : "")
    : `/api/sessions/${encodeURIComponent(sessionId)}/info`;
  try {
    const info = await fetchJson(url);
    if (titleEl) titleEl.textContent = (info && info.title) || "Untitled session";
    if (agentEl) agentEl.textContent = (info && info.agent) || "—";
    const model =
      info && info.model && typeof info.model === "object" ? info.model : {};
    const providerId =
      (info && info.provider_id) || model.providerID || model.provider_id || "";
    const modelId =
      (info && info.model_id) || model.id || model.modelID || model.model_id || "";
    const variant = (info && info.variant) || model.variant || "";
    if (modelEl) {
      modelEl.textContent = modelId
        ? formatProviderModel(providerId, modelId, variant)
        : "default model";
    }
    if (createdEl) createdEl.textContent = (info && info.created_at) || "—";
    if (updatedEl) updatedEl.textContent = (info && info.updated_at) || "—";
    return info;
  } catch (e) {
    const message =
      "Session info unavailable: " + (e && e.message ? e.message : String(e));
    if (titleEl) titleEl.textContent = message;
    if (agentEl) agentEl.textContent = "";
    if (modelEl) modelEl.textContent = "";
    if (createdEl) createdEl.textContent = "";
    if (updatedEl) updatedEl.textContent = "";
    return null;
  }
}

async function openChildSession(childSessionId) {
  const target = String(childSessionId || "").trim();
  if (!target) return;
  const cardId = activeSessionChatCardId() || (currentCard && currentCard.id) || lastSessionCardId;
  if (!cardId) return openSessionById(target);
  const from = currentSessionViewId();
  if (from && from !== target) sessionViewStack.push(from);
  viewedSessionId = target;
  viewedSessionCardId = cardId;
  updateSessionViewNav();
  await loadSessionMessages(cardId);
  const bodyEl = $("session-viewer-body");
  if (bodyEl) bodyEl.scrollTop = 0;
}

async function backToParentSession() {
  const activeCard = activeSessionChatCard() || currentCard;
  const cardId = activeSessionChatCardId() || (activeCard && activeCard.id) || lastSessionCardId;
  if (!cardId || !viewedSessionCardId) {
    // Standalone subagent view (opened by session id, no card): backing
    // out closes the active session tab, returning to the coordinator tab.
    if (viewedSessionId && !viewedSessionCardId) {
      sessionViewStack.length = 0;
      closeSessionViewer();
    }
    return;
  }
  const previous = sessionViewStack.pop() || null;
  const cardSessionId =
    activeCard && activeCard.session_id ? String(activeCard.session_id) : "";
  viewedSessionId = previous && previous !== cardSessionId ? previous : null;
  viewedSessionCardId = cardId;
  updateSessionViewNav();
  await loadSessionMessages(cardId);
  const bodyEl = $("session-viewer-body");
  if (bodyEl) chatShellScrollToBottom(bodyEl);
}

function captureOpenDetails(container) {
  const snapshot = [];
  if (!container) return snapshot;
  for (const child of Array.from(container.children)) {
    if (!child.dataset || !child.dataset.chatKey) continue;
    child.querySelectorAll("details").forEach((d, i) => {
      snapshot.push({ key: child.dataset.chatKey, index: i, open: !!d.open });
    });
  }
  return snapshot;
}

function restoreOpenDetails(container, snapshot) {
  if (!container || !Array.isArray(snapshot)) return;
  const byKey = new Map();
  for (const child of Array.from(container.children)) {
    if (child.dataset && child.dataset.chatKey) byKey.set(child.dataset.chatKey, child);
  }
  for (const entry of snapshot) {
    const child = byKey.get(entry.key);
    if (!child) continue;
    const d = child.querySelectorAll("details")[entry.index];
    if (d) d.open = !!entry.open;
  }
}

function rememberChatState(state, nodes) {
  state.signatures = new Map();
  state.keys = [];
  for (const node of nodes) {
    const key = node.dataset ? (node.dataset.chatKey || "") : "";
    if (!key) continue;
    state.signatures.set(key, node.dataset.chatSig || "");
    state.keys.push(key);
  }
}

// Drop card-session optimistic user bubbles once the durable transcript
// represents them (by message id/key or normalized user text), so a reload
// while a send is in flight reconciles to the server echo instead of
// rendering the same user message twice. Optimistic bubbles the transcript
// does not yet represent stay until the echo arrives.
function dropSessionChatOptimisticIfRepresented(container, messages) {
  const el = container || $("session-viewer-body");
  if (!el) return;
  const durableKeys = new Set();
  const durableUserTexts = [];
  for (const msg of messages || []) {
    if (!msg || sessionMessageKind(msg) !== "user") continue;
    durableKeys.add(sessionMessageKey(msg));
    durableUserTexts.push(
      normalizeChatMatchText(parseCoordinatorUserPrompt(sessionTextOf(msg)).userText)
    );
  }
  for (const node of Array.from(el.querySelectorAll("[data-chat-optimistic]"))) {
    // A failed-send node carries its own retry state; leave it until the
    // user retries or the transcript re-renders.
    if (node.hasAttribute("data-chat-failed")) continue;
    const key = (node.dataset && node.dataset.chatKey) || "";
    const optimisticText = normalizeChatMatchText(
      (node.dataset && node.dataset.optimisticText) || node.textContent || ""
    );
    if (!key && !optimisticText) continue;
    // Durable keys come from sessionMessageKey ("s:<id>..."), while the
    // optimistic node's own key has no such prefix: accept either form.
    const keyMatches = !!key && (durableKeys.has(key) || durableKeys.has("s:" + key));
    const textMatches =
      !!optimisticText && durableUserTexts.some((text) => text.includes(optimisticText));
    if (keyMatches || textMatches) node.remove();
  }
}

// Optimistic user bubbles belong to the transcript that produced them: a
// card/session switch must not leave a phantom bubble behind (the
// coordinator surface clears its provisional nodes the same way).
function clearSessionChatOptimistic() {
  const el = $("session-viewer-body");
  if (!el) return;
  el.querySelectorAll("[data-chat-optimistic]").forEach((node) => node.remove());
}

// Normalized text of card-session optimistic user bubbles currently on
// screen. Their durable echoes must reconcile without replaying the enter
// animation (no blink), mirroring coordinatorOptimisticUserTexts.
function sessionOptimisticUserTexts(container) {
  const el = container || $("session-viewer-body");
  return optimisticUserTexts(el, "[data-chat-optimistic]", (node) => {
    const recorded = node.dataset && node.dataset.optimisticText;
    const bubble = node.querySelector ? node.querySelector(".sv-user-bubble") : null;
    return recorded || (bubble ? bubble.textContent : node.textContent);
  });
}

function renderSessionTranscript(messages, container, card) {
  let el = null;
  if (typeof container === "string") el = $(container);
  else if (container) el = container;
  if (!el) el = $("session-viewer-body") || $("session-viewer");
  if (!el) return;
  const effectiveCard = card || currentCard;
  const findSnapshot = chatFindSnapshot(el);
  if (findSnapshot) clearChatFind(el);
  const rawList = Array.isArray(messages) ? messages : asArray(messages, ["messages", "data"]);
  const list = [...rawList].sort((a, b) => {
    const aCreated = a && a.time ? Number(a.time.created) : NaN;
    const bCreated = b && b.time ? Number(b.time.created) : NaN;
    if (Number.isFinite(aCreated) && Number.isFinite(bCreated)) {
      return aCreated - bCreated;
    }
    return 0;
  });
  const isLiveCoordinatorHolder =
    !!(el.dataset && el.dataset.liveCoordinatorTranscript === "true");
  const jumpButtonId =
    el.id === "coordinator-chat-messages" || isLiveCoordinatorHolder
      ? "coordinator-chat-jump-latest"
      : "session-viewer-jump-latest";
  const isCoordinator = el.id === "coordinator-chat-messages" || isLiveCoordinatorHolder;
  // Optimistic user bubbles already on screen: their durable echoes must
  // reconcile without replaying the enter animation (no blink).
  let visibleOptimisticTexts = [];
  if (!isCoordinator) visibleOptimisticTexts = sessionOptimisticUserTexts(el);
  else if (!isLiveCoordinatorHolder) visibleOptimisticTexts = coordinatorOptimisticUserTexts(el);
  const existingByKey = new Map();
  for (const child of Array.from(el.children)) {
    const key = child.dataset ? child.dataset.chatKey : "";
    if (key && !child.hasAttribute("data-chat-preserve")) existingByKey.set(key, child);
  }
    const nodes = [];
  for (const msg of list) {
    const key = sessionMessageKey(msg);
    const sig = sessionMessageSignature(msg);
    const existing = existingByKey.get(key);
    if (existing && chatNodeReusable(existing.dataset.chatSig, sig)) {
      // Unchanged message: reuse the live node instead of re-rendering its
      // Markdown and re-parsing its HTML on every poll.
      nodes.push(existing);
      continue;
    }
    const node = sessionMessageElement(msg, effectiveCard, visibleOptimisticTexts);
    if (node) {
      // Surface-specific key attributes (parity 3/6 incremental patching).
      if (node.dataset && node.dataset.chatKey) {
        node.setAttribute(
          isCoordinator ? "data-coordinator-chat-key" : "data-session-key",
          node.dataset.chatKey
        );
      }
      nodes.push(node);
    }
  }
  // Full transcript into the main coordinator list supersedes the live
  // holder and any optimistic bubble the transcript already represents
  // (the holder itself renders through here too — never clear it into
  // itself). Without this, preserve nodes render the same messages
  // alongside the transcript's copies after every stream/reload render.
  if (isCoordinator && !isLiveCoordinatorHolder && nodes.length > 0) {
    clearCoordinatorChatLiveHolders(el);
    dropCoordinatorChatOptimisticIfRepresented(
      el,
      nodes
        .filter((node) => node.classList && node.classList.contains("sv-user"))
        .map((node) => node.textContent || "")
    );
  }
  if (!isCoordinator && nodes.length > 0) {
    dropSessionChatOptimisticIfRepresented(el, list);
  }
  const openDetails = captureOpenDetails(el);
  rememberChatState(isCoordinator ? coordinatorChatState : sessionTranscriptState, nodes);
  if (nodes.length === 0) {
    const empty = document.createElement("p");
    empty.className = "sv-empty";
    empty.textContent = "No messages yet.";
    empty.dataset.chatKey = "__empty__";
    empty.dataset.chatSig = "empty";
    patchChatMessageList(el, [empty], { jumpButtonId });
    restoreChatFind(el, findSnapshot);
    restoreOpenDetails(el, openDetails);
    return;
  }
  const patched = patchChatMessageList(el, nodes, {
    jumpButtonId,
    keepOptimistic: sessionChatSendInFlight || coordinatorChatSendInFlight,
  });
  for (const child of Array.from(el.children)) {
    if (child.dataset && child.dataset.chatKey) {
      child.setAttribute(
        isCoordinator ? "data-coordinator-chat-key" : "data-session-key",
        child.dataset.chatKey
      );
    }
  }
  if (!isCoordinator) {
    const jumpWrap = $("session-jump-latest");
    const jumpBtn = $("session-viewer-jump-latest");
    if (jumpWrap && jumpBtn) jumpWrap.hidden = jumpBtn.hidden;
  }
  // Only nodes replaced by the patcher lost their listeners; new nodes were
  // bound when sessionMessageElement built them.
  for (const child of patched.changed) rebindChatCopy(child);
  restoreChatFind(el, findSnapshot);
  restoreOpenDetails(el, openDetails);
  if (isCoordinator && !isLiveCoordinatorHolder) {
    positionCoordinatorOptimisticBubble(el);
  }
}

function sessionMessagesRunning(messages) {
  // In a child-session view the card's own running flag describes
  // the parent session; it does not determine the viewed transcript.
  if (!viewedSessionId && cardSessionRunning(activeSessionChatCard() || currentCard)) return true;
  // The transcript is intentionally not scanned: stale live_child_session_ids
  // on settled cards and historical running/streaming/pending tool parts
  // (OPENCO-70 async subagent parts stay `running` forever) are not current
  // liveness. Live turns are reported by the stream events instead.
  return false;
}

function renderSessionPermissions(list, cardId) {
  const container = $("session-permissions");
  if (!container) return;
  container.innerHTML = "";
  const permissions = Array.isArray(list) ? list : asArray(list, ["permissions", "data"]);
  if (!permissions || permissions.length === 0) return;
  const effectiveCardId =
    cardId || lastSessionCardId || (currentCard && currentCard.id);
  for (const perm of permissions) {
    if (!perm || typeof perm !== "object") continue;
    const sessionID =
      perm.sessionID || perm.sessionId || perm.session_id ||
      (currentCard && currentCard.session_id) || "";
    const requestId =
      perm.id || perm.requestID || perm.requestId || perm.request_id || "";
    const box = document.createElement("div");
    box.className = "permission-request session-permission chat-inline-permission sv-inline-gate sv-inline-permissions";

    const heading = document.createElement("div");
    heading.textContent = "Waiting for permission";
    box.appendChild(heading);

    const action = perm.action || perm.permission || perm.type || "";
    if (action) {
      const actionEl = document.createElement("div");
      actionEl.className = "session-permission-action";
      actionEl.textContent = String(action);
      box.appendChild(actionEl);
    }

    let resourcesText = "";
    if (Array.isArray(perm.resources)) {
      resourcesText = perm.resources.join(", ");
    } else if (typeof perm.resources === "string") {
      resourcesText = perm.resources;
    } else if (Array.isArray(perm.resource)) {
      resourcesText = perm.resource.join(", ");
    } else if (perm.resource) {
      resourcesText = String(perm.resource);
    }
    if (resourcesText) {
      const resourcesEl = document.createElement("div");
      resourcesEl.className = "session-permission-resources";
      resourcesEl.textContent = resourcesText;
      box.appendChild(resourcesEl);
    }

    if (perm.message) {
      const messageEl = document.createElement("div");
      messageEl.className = "session-permission-message";
      messageEl.textContent = String(perm.message);
      box.appendChild(messageEl);
    }

    const actions = document.createElement("div");
    actions.className = "actions";
    const replies = [["Allow once", "once"], ["Always", "always"], ["Reject", "reject"]];
    for (const [label, reply] of replies) {
      const btn = document.createElement("button");
      btn.type = "button";
      if (reply === "reject") btn.className = "danger";
      btn.textContent = label;
      btn.addEventListener("click", async () => {
        try {
          await fetchJson(
            `/api/opencode/permissions/${encodeURIComponent(sessionID)}/${encodeURIComponent(requestId)}/reply`,
            jsonOptions("POST", { reply: reply })
          );
          await loadSessionMessages(effectiveCardId);
        } catch (e) {
          setMessage("Failed to reply to permission: " + e.message);
        }
      });
      actions.appendChild(btn);
    }
    box.appendChild(actions);
    container.appendChild(box);
  }
}

function updateSessionComposerState() {
  const input = $("session-chat-input");
  const sendBtn = $("session-chat-send-btn");
  const stopBtn = $("session-chat-stop-btn");
  if (sendBtn) {
    const hasText = input && input.value.trim();
      // While viewing a child session the composer (which posts to
      // the card's own session) is disabled; go back first. While
      // merely busy the button queues the follow-up instead of
      // hard-disabling.
      sendBtn.disabled =
        !!viewedSessionId ||
        (!hasText && pendingSessionAttachments.length === 0);
      sendBtn.textContent =
        sessionChatSendInFlight || sessionChatRunning ? "Queue" : "Send";
  }
  if (stopBtn) {
      // Stop interrupts the card's own session, so it is hidden while
      // a child session is being viewed. It stays usable mid-tool-call
      // (running without a send in flight); only a send that has not
      // yet started the run disables it.
      stopBtn.hidden = !!viewedSessionId || !(sessionChatRunning || sessionChatSendInFlight);
      stopBtn.disabled = chatStreamStopDisabled({
        sendInFlight: sessionChatSendInFlight,
        running: sessionChatRunning,
      });
  }
}

function updateSessionWaitingState(state) {
  const opts = state || {};
  const waitingPermission = !!opts.waitingPermission;
  const waitingQuestion = !!opts.waitingQuestion;
  const waiting = waitingPermission || waitingQuestion;
  const viewer = $("session-viewer");
  if (viewer) viewer.classList.toggle("waiting-for-input", waiting);
  const noteEl = $("session-chat-waiting-note");
  if (noteEl) {
    noteEl.hidden = !waiting;
    noteEl.textContent = waitingPermission
      ? "The agent is waiting for a permission decision (inline above)."
      : waitingQuestion
        ? "The agent is waiting for your answer (inline above)."
        : "";
  }
  return waiting;
}

function updateSessionChatStatus(state) {
  const opts = state || {};
  sessionChatRunning = !!opts.running;
  const statusEl = $("session-viewer-status");
  const noteEl = $("session-chat-waiting-note");
  const waitingPermission = !!opts.waitingPermission;
  const waitingQuestion = !!opts.waitingQuestion;
  const waiting = waitingPermission || waitingQuestion;
  // Live stream events carry a real step label ("Running bash…", etc.);
  // waiting states still win over the running step.
  const stepLabel =
    typeof opts.step === "string" ? opts.step : chatStreamStepLabel(opts.step);
  let text = opts.running ? (stepLabel ? "● " + stepLabel : "● running") : "idle";
  if (waitingPermission) text = "Waiting for permission";
  else if (waitingQuestion) text = "Waiting for your answer";
  if (statusEl) {
    statusEl.textContent = text;
    statusEl.className =
      "chat-shell-status sv-status" +
      (waiting ? " is-waiting" : opts.running ? " is-running" : "");
  }
  const bodyEl = $("session-viewer-body");
  if (bodyEl) bodyEl.setAttribute("aria-busy", (opts.running || waiting) ? "true" : "false");
  updateSessionWaitingState(opts);
  updateChatActivity("session", {
    running: !!(opts.running || waiting),
    label: waiting
      ? (waitingPermission ? "Waiting for permission" : "Waiting for your answer")
      : (stepLabel || (opts.running ? "Waiting for model…" : "")),
    kind: waiting
      ? (waitingPermission ? "waiting-permission" : "waiting-answer")
      : chatActivityKindFromLabel(stepLabel),
  });
  updateSessionComposerState();
  // The turn finished: deliver the oldest queued follow-up, in order.
  if (!opts.running && !waiting) flushSessionChatQueue();
}

function appendOptimisticSessionMessage(text, files) {
  const bodyEl = $("session-viewer-body");
  if (!bodyEl) return null;
  const stickToBottom = chatShellNearBottom(bodyEl);
  const key = "optimistic-" + Date.now();
  const msg = {
    type: "user",
    id: key,
    text: text || "",
    files: (files || []).map((f) => ({ name: f.name, mime: f.mime })),
  };
  const el = sessionMessageElement(msg, activeSessionChatCard() || currentCard);
  if (!el) return null;
  el.setAttribute("data-chat-optimistic", "true");
  el.setAttribute("data-chat-preserve", "true");
  el.dataset.chatKey = key;
  el.dataset.optimisticText = String(text || "");
  bodyEl.appendChild(el);
  if (stickToBottom) chatShellScrollToBottom(bodyEl);
  return el;
}

// A rejected card-session send must never leave a phantom successful
// user bubble: remove the optimistic node and render an inline failed-send
// row with the error and a Retry button that resends the same text/files.
function markSessionChatSendFailed(optimisticEl, text, files, cardId, errorMessage) {
  if (optimisticEl && typeof optimisticEl.remove === "function") optimisticEl.remove();
  const bodyEl = $("session-viewer-body");
  if (!bodyEl) return null;
  // The row belongs to the card whose send failed: never inject it into
  // another card's transcript after the user switched away mid-send.
  const activeCardId = activeSessionChatCardId();
  if (String(cardId || "") !== String(activeCardId)) return null;
  const row = document.createElement("div");
  row.className = "sv-send-error";
  row.setAttribute("data-chat-failed", "true");
  row.setAttribute("role", "alert");
  row.dataset.chatKey = "failed:" + newCoordinatorQueueEntryId();
  const textEl = document.createElement("div");
  textEl.className = "sv-send-error-text";
  textEl.textContent = "Failed to send: " + String(errorMessage || "unknown error");
  row.appendChild(textEl);
  const retryBtn = document.createElement("button");
  retryBtn.type = "button";
  retryBtn.className = "chat-send-retry-btn";
  retryBtn.textContent = "Retry";
  retryBtn.addEventListener("click", async () => {
    // Keep the row if another send is running: sendSessionChatWith would
    // refuse it and the retry would otherwise vanish silently.
    if (sessionChatSendInFlight || sessionChatSendDepth > 0) return;
    if (row.parentNode) row.remove();
    await sendSessionChatWith(text, files || [], cardId, false);
  });
  row.appendChild(retryBtn);
  bodyEl.appendChild(row);
  chatShellScrollToBottom(bodyEl);
  return row;
}

function queueSessionChatMessage(text, files, cardId) {
  sessionChatQueue.push({
    id: newCoordinatorQueueEntryId(),
    text: String(text || ""),
    files: (files || []).slice(),
    cardId: cardId || activeSessionChatCardId() || (currentCard ? currentCard.id : null),
  });
  saveSessionChatQueue();
  renderSessionChatQueue();
}

async function flushSessionChatQueue() {
  // Depth guard: a status poll landing inside an in-flight send must not
  // flush (that send's finally would clobber the flushed send's flag);
  // the send itself flushes from its finally once depth reaches zero.
  if (sessionChatSendDepth > 0 || sessionChatSendInFlight || sessionChatRunning || sessionChatQueue.length === 0) return;
  // Only flush an entry belonging to the active session tab's card; another
  // card's queued follow-ups wait (intact) until its session is opened
  // again — they are neither sent to this card nor dropped behind it.
  const activeCard = activeSessionChatCard() || currentCard;
  if (!activeCard) return;
  const index = sessionChatQueue.findIndex(
    (q) => q && q.cardId && String(q.cardId) === String(activeCard.id)
  );
  if (index < 0) return;
  const next = sessionChatQueue[index];
  sessionChatQueue.splice(index, 1);
  saveSessionChatQueue();
  renderSessionChatQueue();
  await sendSessionChatWith(next.text, next.files, next.cardId);
}

async function sendSessionChat() {
  const activeCard = activeSessionChatCard() || currentCard;
  if (!activeCard) return;
  if (viewedSessionId) {
    setMessage("Go back to the card session before sending a message.");
    return;
  }
  const inputEl = $("session-chat-input");
  const text = inputEl ? inputEl.value.trim() : "";
  if (text) {
    const shellState = chatShellModeState(text, {
      readOnly: !!viewedSessionId || !!(inputEl && inputEl.disabled),
    });
    if (shellState.shell) {
      if (!shellState.canExecute) return;
      await executeChatShellCommand("session", shellState.command);
      return;
    }
  }
  const files = pendingSessionAttachments.slice();
  if (!text && files.length === 0) return;
  const cardId = activeCard.id;
  const historyKey = chatPromptHistoryKey({ surface: "session", cardId: cardId });
  if (historyKey && text) {
    recordChatPromptHistory(historyKey, text);
    resetChatPromptHistoryState("session");
  }
  // Slash commands route to the command endpoint (known names only);
  // unknown ones are explained and the draft is kept.
  const slash = parseChatSlashCommand(text);
  if (slash) {
    const dispatched = await submitChatSlashCommand("session", slash, files);
    if (dispatched) {
      pendingSessionAttachments = [];
      renderSessionAttachmentChips();
      clearChatDraft(sessionDraftKey(cardId));
      saveSessionDraft();
      updateSessionComposerState();
    }
    return;
  }
  clearChatCommandOutput("session");
  // Queue-while-busy: instead of refusing, queue visibly and deliver in
  // order after the current turn (see flushSessionChatQueue).
  if (sessionChatSendInFlight || sessionChatRunning) {
    queueSessionChatMessage(text, files, cardId);
    if (inputEl) inputEl.value = "";
    pendingSessionAttachments = [];
    renderSessionAttachmentChips();
    saveSessionDraft();
    hideChatComposerMenu("session");
    updateSessionComposerState();
    if (inputEl) inputEl.focus();
    return;
  }
  await sendSessionChatWith(text, files, cardId, true);
}

async function sendSessionChatWith(text, files, cardId, clearComposer) {
  if (!cardId || sessionChatSendInFlight || sessionChatSendDepth > 0) return false;
  const inputEl = $("session-chat-input");
  sessionChatSendDepth += 1;
  sessionChatSendInFlight = true;
  sessionChatRunning = true;
  updateChatActivity("session", { running: true, label: "Waiting for model…", kind: "waiting-model" });
  updateSessionComposerState();
  const optimisticEl = appendOptimisticSessionMessage(text, files);
  clearChatFailedSend("session");
  let ok = false;
  try {
    const payload = { text };
    if (files.length) payload.files = files;
    await fetchJson(`/api/cards/${cardId}/session-prompt`, jsonOptions("POST", payload));
    ok = true;
    const sendCardIsActive = String(cardId) === activeSessionChatCardId();
    if (clearComposer && sendCardIsActive) {
      if (inputEl) inputEl.value = "";
      pendingSessionAttachments = [];
      renderSessionAttachmentChips();
    } else if (clearComposer) {
      // The user switched tabs while the send was in flight: clear the
      // sending tab's saved draft instead of another tab's composer.
      const sendTab = findChatTabByCardId(cardId);
      if (sendTab) {
        sendTab.draft = "";
        sendTab.attachments = [];
      }
    }
    clearChatDraft(sessionDraftKey(cardId));
    if (String(cardId) === activeSessionChatCardId()) {
      await loadSessionMessages(cardId);
      const bodyEl = $("session-viewer-body");
      if (bodyEl && chatShellNearBottom(bodyEl)) chatShellScrollToBottom(bodyEl);
    } else {
      // Reloading a background tab's card would overwrite the active tab's
      // transcript: mark it for a refresh when the user switches back.
      const sendTab = findChatTabByCardId(cardId);
      if (sendTab) sendTab.needsRefresh = true;
    }
  } catch (e) {
    // Failed sends restore the draft (text + attachments), replace the
    // optimistic bubble with an inline failed-send row + Retry, and show
    // the error.
    markSessionChatSendFailed(optimisticEl, text, files, cardId, e?.message || e);
    if (String(cardId) === activeSessionChatCardId()) {
      if (inputEl && !inputEl.value) inputEl.value = text;
      if (pendingSessionAttachments.length === 0) pendingSessionAttachments = files;
      renderSessionAttachmentChips();
      saveSessionDraft();
      showChatFailedSend("session", {
        kind: "send",
        text,
        files: files || [],
        cardId,
        clearComposer: clearComposer !== false,
      }, "Failed to send session message: " + e.message);
      if (inputEl) inputEl.focus();
    } else {
      // Another tab is active now: keep the failed message with the tab it
      // was sent from so switching back restores it.
      const sendTab = findChatTabByCardId(cardId);
      if (sendTab) {
        if (!sendTab.draft) sendTab.draft = text;
        if (!sendTab.attachments || sendTab.attachments.length === 0) {
          sendTab.attachments = (files || []).slice();
        }
      }
    }
    setMessage("Failed to send session message: " + e.message);
  } finally {
    sessionChatSendDepth = Math.max(0, sessionChatSendDepth - 1);
    sessionChatSendInFlight = sessionChatSendDepth > 0;
    updateSessionComposerState();
  }
  syncActiveChatTabState(cardId);
  // Deliver the next queued follow-up once this turn is idle.
  if (!sessionChatRunning) await flushSessionChatQueue();
  return ok;
}

function renderSessionInlineQuestions(questions) {
  const container = $("session-inline-questions");
  if (!container) return;
  container.innerHTML = "";
  container.classList.add("sv-inline-questions");
  for (const question of questions || []) {
    const el = renderQuestion(question, { inline: true });
    el.classList.add("chat-inline-question");
    el.classList.add("sv-inline-gate");
    container.appendChild(el);
  }
}

function renderSessionQuestions(questions) {
  renderSessionInlineQuestions(questions);
}

async function loadSessionGates(cardId, cardForHeader, expectedGeneration) {
  // Gates render into shared containers, so a fetch started for one tab must
  // never paint after a tab switch bumped sessionLoadGeneration: check the
  // expected generation before fetching, between the two fetches and before
  // each render.
  const guardedGeneration =
    typeof expectedGeneration === "number" ? expectedGeneration : null;
  const isStale = () =>
    guardedGeneration !== null && guardedGeneration !== sessionLoadGeneration;
  const emptyGates = () => ({ sessionPermissions: [], sessionQuestions: [] });
  if (isStale()) return emptyGates();
  const id = cardId || lastSessionCardId || (currentCard && currentCard.id);
  if (!id) return emptyGates();
  const card =
    cardForHeader ||
    (currentCard && String(currentCard.id) === String(id) ? currentCard : null);
  let sessionPermissions = [];
  try {
    const permissionData = await fetchJson(`/api/cards/${id}/session-permissions`);
    sessionPermissions = Array.isArray(permissionData)
      ? permissionData
      : asArray(permissionData, ["permissions", "data"]);
  } catch (e) {
    sessionPermissions = [];
  }
  if (isStale()) return emptyGates();
  renderSessionPermissions(sessionPermissions, id);
  // Inline agent questions for this session (chat parity 4/6); the
  // sidebar inbox keeps working from the same endpoint.
  let sessionQuestions = [];
  try {
    const questionData = await fetchJson("/api/opencode/questions");
    const allQuestions = asArray(questionData, ["questions", "forms"]);
    const sid = card && card.session_id ? String(card.session_id) : "";
    sessionQuestions = allQuestions.filter((q) => {
      const qsid = String(q.sessionID || q.sessionId || q.session_id || "");
      return !sid || !qsid || qsid === sid;
    });
  } catch (e) {
    sessionQuestions = [];
  }
  if (isStale()) return emptyGates();
  renderSessionQuestions(sessionQuestions);
  return { sessionPermissions, sessionQuestions };
}

// Shared failed-transcript state for the session viewer: renders (and
// patches) a single error row so a later successful reload replaces it.
function renderSessionMessagesError(container, message) {
  if (!container) return;
  const err = document.createElement("div");
  err.className = "sv-error";
  err.setAttribute("role", "alert");
  err.textContent = "Failed to load session messages: " + message;
  err.dataset.chatKey = "__error__";
  err.dataset.chatSig = chatSigOf(err.textContent);
  patchChatMessageList(container, [err], { jumpButtonId: "session-viewer-jump-latest" });
  showChatLoadError("session", "Failed to load session messages: " + message);
}

// Load one older page of the viewed session transcript (called when the
// session viewer body is scrolled near the top). Merges into the live
// transcript, dedupes by id and keeps the scroll anchor in place.
async function loadOlderSessionTranscript() {
  if (sessionChatLoadingOlder || !sessionChatNextCursor) return;
  const baseUrl = sessionChatCursorUrl;
  if (!baseUrl) return;
  const bodyEl = $("session-viewer-body");
  if (!bodyEl) return;
  const cursor = sessionChatNextCursor;
  sessionChatLoadingOlder = true;
  try {
    const prevTop = bodyEl.scrollTop;
    const prevHeight = bodyEl.scrollHeight;
    const page = await fetchJson(
      `${baseUrl}?limit=${CHAT_OLDER_PAGE_LIMIT}&cursor=${encodeURIComponent(cursor)}`
    );
    // Drop a page that belongs to a transcript the viewer has left.
    if (sessionChatCursorUrl !== baseUrl) return;
    sessionChatNextCursor = chatPageNextCursor(page);
    sessionTranscriptMessages = mergeOlderTranscriptMessages(
      sessionTranscriptMessages,
      transcriptPageMessages(page)
    );
    renderSessionTranscript(
      sessionTranscriptMessages,
      bodyEl,
      activeSessionChatCard() || currentCard
    );
    bodyEl.scrollTop = prependScrollTop(prevTop, prevHeight, bodyEl.scrollHeight);
    syncActiveChatTabState();
  } catch (e) {
    if (sessionChatCursorUrl === baseUrl) {
      setMessage("Failed to load older session messages: " + e.message);
    }
  } finally {
    sessionChatLoadingOlder = false;
  }
}

async function loadSessionMessages(cardId, options) {
  const opts = options || {};
  const id = cardId || lastSessionCardId || (currentCard && currentCard.id);
  if (!id) return;
  const loadGeneration = ++sessionLoadGeneration;
  sessionLoadPendingGeneration = loadGeneration;
  const cardChanged = lastSessionCardId && String(lastSessionCardId) !== String(id);
  lastSessionCardId = id;
  // Restore any persisted follow-ups for this card (survives a reload) and
  // scope the visible chips to the card being loaded.
  restoreSessionChatQueue();
  renderSessionChatQueue();
  // Child-session view (subtask navigation): switching cards drops
  // the child view; auto-refresh for the same card keeps it, so a
  // poll never yanks the user back to the parent transcript.
  if (viewedSessionCardId && String(viewedSessionCardId) !== String(id)) {
    resetSessionViewNavigation();
  }
  if (opts.sessionId !== undefined) {
    viewedSessionId = opts.sessionId ? String(opts.sessionId) : null;
    viewedSessionCardId = id;
  }
  const viewingChildId =
    viewedSessionCardId && String(viewedSessionCardId) === String(id)
      ? viewedSessionId
      : null;
  const viewer = $("session-viewer");
  if (cardChanged && viewer && !viewer.hidden) {
    // Switching cards must not leak the previous card's draft.
    lastSessionDraftCardId = null;
    restoreSessionDraft();
  }
  const cardForHeader = sessionCardForChat(id);
  const sessionIdEl = $("session-viewer-session-id");
  const targetSessionId = viewingChildId
    ? String(viewingChildId)
    : cardForHeader && cardForHeader.session_id
      ? String(cardForHeader.session_id)
      : "";
  if (sessionIdEl) {
    sessionIdEl.textContent = viewingChildId
      ? String(viewingChildId)
      : cardForHeader && cardForHeader.session_id ? String(cardForHeader.session_id) : "";
  }
  // Re-key/reset the live-stream reducer + transcript cache whenever the
  // viewed card/session changes, so per-session seq restarting at 1 for the
  // new session applies instead of being dropped as a duplicate of the old
  // session's lastSeq/versions.
  const previousStateSessionId = String(
    (sessionStreamState && sessionStreamState.sessionId) || ""
  );
  const sessionChanged =
    !!cardChanged || targetSessionId !== previousStateSessionId;
  if (sessionChanged) {
    // The previous card/session's optimistic bubbles must not leak into
    // this transcript (patchChatMessageList never removes preserve nodes).
    clearSessionChatOptimistic();
    const resetState = cardChanged
      ? chatStreamStateInit("", "")
      : sessionStreamState;
    sessionStreamState = chatStreamStateForSession(
      resetState,
      targetSessionId
    );
    sessionTranscriptMessages = [];
    sessionChatNextCursor = null;
    sessionChatCursorUrl = null;
    sessionChatLoadingOlder = false;
  } else {
    sessionStreamState = chatStreamStateForSession(
      sessionStreamState,
      targetSessionId
    );
  }
  const agentModelEl = $("session-viewer-agent-model");
  if (agentModelEl && cardForHeader) {
    const slug = cardForHeader.agent_slug || cardForHeader.agent_id || "";
    const modelLabel = cardForHeader.agent_model_id
      ? formatProviderModel(cardForHeader.agent_provider_id, cardForHeader.agent_model_id, cardForHeader.agent_variant)
      : "";
    agentModelEl.textContent = [slug, modelLabel].filter(Boolean).join(" · ");
  }
  const titleEl = $("session-viewer-title");
  if (titleEl && cardForHeader) {
    titleEl.textContent =
      (cardForHeader.ticket_key ? cardForHeader.ticket_key + " · " : "") +
      (cardForHeader.title || "Session");
  }
  const bodyEl = $("session-viewer-body") || viewer;
  // Watermark at load start (same reload race as the coordinator
  // surface): live events arriving during the fetch merge into
  // sessionTranscriptMessages and must survive the snapshot.
  const streamWatermark = captureChatStreamWatermark(
    sessionTranscriptMessages,
    sessionStreamState
  );
  bindLoadOlderOnScroll(bodyEl, loadOlderSessionTranscript);
  let messages = [];
  let loadFailed = false;
  try {
    const messagesUrl = viewingChildId
      ? `/api/cards/${id}/sessions/${encodeURIComponent(viewingChildId)}/messages`
      : `/api/cards/${id}/messages`;
    const data = await fetchJson(messagesUrl);
    if (loadGeneration !== sessionLoadGeneration) return;
    messages = Array.isArray(data) ? data : asArray(data, ["messages", "data"]);
    const arrivals = mergeChatLiveArrivals(
      messages,
      sessionTranscriptMessages,
      streamWatermark,
      sessionStreamState
    );
    // Shared live-stream cache: part events merge into this same array.
    sessionTranscriptMessages = messages;
    sessionChatNextCursor = chatPageNextCursor(data);
    sessionChatCursorUrl = messagesUrl;
    renderSessionTranscript(
      sessionTranscriptMessages,
      bodyEl,
      cardForHeader || activeSessionChatCard() || currentCard
    );
    if (typeof opts.onRendered === "function") {
      try {
        opts.onRendered();
      } catch (e) {
        /* ignore render hook errors */
      }
    }
    // A full fetch reconciles the reducer only up to what the snapshot
    // reflects; see resyncChatStreamAfterLoad.
    sessionStreamState = resyncChatStreamAfterLoad(
      sessionStreamState,
      streamWatermark,
      arrivals
    );
  } catch (e) {
    if (loadGeneration !== sessionLoadGeneration) return;
    loadFailed = true;
    renderSessionMessagesError(bodyEl, e.message);
    setMessage("Failed to load session messages: " + e.message);
  }
  if (loadGeneration !== sessionLoadGeneration) return;
  if (!loadFailed) clearChatFailedSend("session");
  updateSessionViewNav();
  // Gates load even when the transcript fetch failed: a pending
  // permission/question is exactly what the user needs to see.
  const gates = await loadSessionGates(id, cardForHeader, loadGeneration);
  if (loadGeneration !== sessionLoadGeneration) return;
  const sessionPermissions = gates.sessionPermissions || [];
  const sessionQuestions = gates.sessionQuestions || [];
  updateSessionChatStatus({
    running: sessionMessagesRunning(messages),
    waitingPermission: sessionPermissions.length > 0,
    waitingQuestion: sessionQuestions.length > 0,
  });
  const activeTab = activeSessionChatTab();
  if (
    activeTab &&
    ((activeTab.cardId && String(activeTab.cardId) === String(id)) ||
      (activeTab.sessionId && String(activeTab.sessionId) === String(targetSessionId)))
  ) {
    activeTab.messages = sessionTranscriptMessages;
    activeTab.streamState = sessionStreamState;
    activeTab.nextCursor = sessionChatNextCursor;
    activeTab.cursorUrl = sessionChatCursorUrl;
    activeTab.viewedSessionId = viewedSessionId;
    activeTab.viewedSessionCardId = viewedSessionCardId;
    activeTab.viewedSessionDescriptor = viewedSessionDescriptor;
    activeTab.viewStack = sessionViewStack.slice();
    activeTab.lastSessionCardId = lastSessionCardId;
    activeTab.sessionRunning = sessionChatRunning;
    activeTab.activityState = cloneSessionChatActivityState(sessionChatActivityState);
    activeTab.permissions = sessionPermissions;
    activeTab.questions = sessionQuestions;
    if (!activeTab.sessionId && targetSessionId) {
      activeTab.sessionId = String(targetSessionId);
    }
  }
  refreshActiveTabInsightsIfSessionChanged(activeTab);
  if (sessionLoadPendingGeneration === loadGeneration) {
    sessionLoadPendingGeneration = 0;
  }
}

function stopSessionViewerAutoRefresh() {
  if (sessionViewerTimer) {
    clearInterval(sessionViewerTimer);
    sessionViewerTimer = null;
  }
}

function startSessionViewerAutoRefresh() {
  stopSessionViewerAutoRefresh();
  sessionViewerTimer = setInterval(() => {
    const viewer = $("session-viewer");
    if (!viewer || viewer.hidden) return;
    const activeTab = activeSessionChatTab();
    const activeCardId = activeTab
      ? String(activeTab.cardId || (activeTab.card && activeTab.card.id) || "")
      : "";
    const targetId = activeCardId || lastSessionCardId;
    if (!targetId) return;
    // Child/standalone session views reload through openSessionById and live
    // stream merges; this safety poll only covers the card's own transcript.
    if (viewedSessionId) return;
    loadSessionMessages(targetId);
    // Slow safety-net poll: live per-part session_event merges drive the
    // fast path, so this only guards against missed events.
  }, chatStreamFallbackDelayMs());
}

// While the card drawer modal is open, the rest of #app is inert and hidden
// from assistive technology; the drawer and its backdrop are skipped.
// Closing restores each element's previous inert/aria-hidden state.
function setCardDrawerBackgroundInert(inert) {
  const appEl = $("app");
  if (!appEl) return;
  const skipIds = ["card-drawer", "card-drawer-backdrop"];
  if (inert) {
    if (cardDrawerInertEntries) return;
    const entries = [];
    for (const child of Array.from(appEl.children)) {
      if (skipIds.includes(child.id)) continue;
      entries.push({
        el: child,
        inert: !!child.inert,
        ariaHidden: child.getAttribute("aria-hidden"),
      });
      child.inert = true;
      child.setAttribute("aria-hidden", "true");
    }
    cardDrawerInertEntries = entries;
    return;
  }
  if (!cardDrawerInertEntries) return;
  for (const entry of cardDrawerInertEntries) {
    entry.el.inert = entry.inert;
    if (entry.ariaHidden === null) entry.el.removeAttribute("aria-hidden");
    else entry.el.setAttribute("aria-hidden", entry.ariaHidden);
  }
  cardDrawerInertEntries = null;
}

function handleCardDrawerKeydown(event) {
  const drawer = $("card-drawer");
  if (!drawer || drawer.hidden) return;
  if (event.defaultPrevented) return;
  if (event.key === "Escape") {
    event.preventDefault();
    closeDrawer();
    return;
  }
  if (event.key !== "Tab") return;
  const focusable = Array.from(
    drawer.querySelectorAll(
      'button:not([disabled]), textarea:not([disabled]), input:not([disabled]), select:not([disabled]), a[href], [tabindex]:not([tabindex="-1"])'
    )
  ).filter((el) => !el.hidden && el.offsetParent !== null);
  if (focusable.length === 0) return;
  const first = focusable[0];
  const last = focusable[focusable.length - 1];
  if (event.shiftKey && document.activeElement === first) {
    event.preventDefault();
    last.focus();
  } else if (!event.shiftKey && document.activeElement === last) {
    event.preventDefault();
    first.focus();
  }
}

function closeSessionViewer() {
  const active = chatTabsActive(chatTabsState);
  if (active && active.kind === "session") {
    saveSessionDraft();
    closeChatTab(active.id);
    return;
  }
  const viewer = $("session-viewer");
  resetSessionViewNavigation();
  if (viewer) viewer.hidden = true;
  if (sessionUpdateReloadTimer) {
    clearTimeout(sessionUpdateReloadTimer);
    sessionUpdateReloadTimer = null;
  }
  if (sessionGatesRefreshTimer) {
    clearTimeout(sessionGatesRefreshTimer);
    sessionGatesRefreshTimer = null;
  }
}

// ---------------------------------------------------------------- create task from session

function resetCreateTaskButton() {
  const btn =
    $("session-viewer-create-task-btn") ||
    document.querySelector(".create-task-from-session-btn");
  if (!btn) return;
  btn.textContent = "Create task from this session";
  btn.disabled = false;
  btn.classList.remove("generating");
}

function cancelCreateTaskFromSession() {
  // Cancel-safe: abort the in-flight generation and invalidate its token so
  // a late response is discarded instead of opening the form unexpectedly.
  createTaskGeneration += 1;
  if (createTaskAbortController) {
    try { createTaskAbortController.abort(); } catch (e) { /* ignore */ }
    createTaskAbortController = null;
  }
  resetCreateTaskButton();
}

function highlightCreatedCard(cardId) {
  highlightedCardId = cardId;
  const el = document.querySelector(
    '[data-card-id="' + String(cardId).replaceAll('"', "") + '"]'
  );
  if (el) {
    el.classList.add("highlighted-card");
    el.classList.add("highlight-source-session");
    if (el.scrollIntoView) el.scrollIntoView({ block: "nearest" });
  }
}

function openNewCardForm(prefill) {
  const opts = prefill || {};
  // The normal card form is the drawer; switch it into create mode with the
  // generated (or, on failure, blank manual-entry) values prefilled.
  pendingCreateFromSession = {
    source_card_id: opts.sourceCardId || opts.source_card_id || null,
    source_session_id: opts.sourceSessionId || opts.source_session_id || null,
    project_id: opts.projectId || opts.project_id || currentProjectId || null,
  };
  currentCard = null;
  currentCardKind = null;
  const headingEl = $("drawer-heading");
  if (headingEl) headingEl.textContent = "New task from session";
  const saveBtnEl = $("drawer-save-btn");
  if (saveBtnEl) saveBtnEl.textContent = "Save";
  const deleteBtnEl = $("drawer-delete-btn");
  if (deleteBtnEl) deleteBtnEl.hidden = true;
  $("drawer-approve-btn").hidden = true;
  $("drawer-request-changes-btn").hidden = true;
  $("drawer-retry-btn").hidden = true;
  $("drawer-retry-btn").textContent = "Retry";
  $("drawer-interrupt-btn").hidden = true;
  const pendingResetEl = $("drawer-pending-acceptance");
  if (pendingResetEl) {
    pendingResetEl.hidden = true;
    pendingResetEl.textContent = "";
    pendingResetEl.classList.remove("is-overdue");
  }
  const viewSessionBtnEl = $("drawer-view-session-btn");
  if (viewSessionBtnEl) viewSessionBtnEl.hidden = true;
  const viewDiffBtnEl = $("drawer-view-diff-btn");
  if (viewDiffBtnEl) viewDiffBtnEl.hidden = true;
  const commentsSectionEl = $("drawer-comments");
  if (commentsSectionEl) commentsSectionEl.hidden = true;
  const commentsListEl = $("drawer-comments-list");
  if (commentsListEl) commentsListEl.innerHTML = "";
  const attachmentsSectionEl = $("drawer-attachments");
  if (attachmentsSectionEl) attachmentsSectionEl.hidden = true;
  const attachmentsListEl = $("drawer-attachments-list");
  if (attachmentsListEl) attachmentsListEl.innerHTML = "";
  const attachmentFileEl = $("drawer-attachment-file");
  if (attachmentFileEl) attachmentFileEl.value = "";
  const linksSectionEl = $("drawer-links");
  if (linksSectionEl) linksSectionEl.hidden = true;
  const linksListEl = $("drawer-links-list");
  if (linksListEl) linksListEl.innerHTML = "";
  const linkErrorEl = $("drawer-link-error");
  if (linkErrorEl) {
    linkErrorEl.textContent = "";
    linkErrorEl.hidden = true;
  }

  $("drawer-title").value = opts.title || "";
  $("drawer-description").value = opts.description || "";
  setDescriptionEditorMode("preview");
  const priorityEl = $("drawer-priority");
  priorityEl.value = opts.priority || "medium";
  $("drawer-labels").value =
    opts.labelsText || labelsToText(opts.labels) || "sessions, ai";
  const newCardProjectId =
    pendingCreateFromSession.project_id || currentProjectId || null;
  // loadAgentsForDrawer(null) synchronously re-populates the select with the
  // empty + built-in build options before it awaits the project's agents, so
  // only the preselected value and hint need setting here.
  const newCardAgents = loadAgentsForDrawer(null);
  const pinnedSelectEl = $("drawer-pinned-agent");
  if (pinnedSelectEl) {
    pinnedSelectEl.value = "build";
    if (pinnedSelectEl.dataset) {
      pinnedSelectEl.dataset.defaultAgentLabel = "build (built-in default)";
    }
  }
  updateDrawerPinnedAgentHint({
    isNewCard: true,
    defaultLabel: "build (built-in default)",
  });
  newCardAgents
    .then((agents) => {
      if (currentCard || !pendingCreateFromSession) return;
      if (
        String(pendingCreateFromSession.project_id || currentProjectId || "") !==
        String(newCardProjectId || "")
      ) {
        return;
      }
      const select = $("drawer-pinned-agent");
      if (select) select.value = "build";
      updateDrawerPinnedAgentHint({
        isNewCard: true,
        defaultLabel: "build (built-in default)",
      });
      return loadNewCardDefaultAgent(newCardProjectId, agents);
    })
    .catch(() => {});
  loadDrawerModelOptions({
    project_id: pendingCreateFromSession.project_id,
    model_provider_id: opts.modelProviderId || opts.model_provider_id || opts.provider_id || "",
    model_id: opts.modelId || opts.model_id || opts.pinned_model_id || "",
    model_variant: opts.modelVariant || opts.model_variant || opts.variant || "",
  }).catch(() => {});

  setMetaRow("drawer-session-row", "drawer-session-id", "", false);
  setMetaRow(
    "drawer-source-session-row",
    "drawer-source-session-id",
    pendingCreateFromSession.source_session_id,
    !!pendingCreateFromSession.source_session_id
  );
  setMetaRow("drawer-agent-row", "drawer-agent-id", "", false);
  setMetaRow("drawer-provider-row", "drawer-agent-provider", "", false);
  setMetaRow("drawer-model-row", "drawer-agent-model", "", false);
  setMetaRow("drawer-attempts-row", "drawer-attempts", "", false);
  setMetaRow("drawer-error-row", "drawer-last-error", "", false);
  setMetaRow("drawer-warning-row", "drawer-warning", "", false);
  const agentInfo = $("drawer-agent-model-info");
  if (agentInfo) agentInfo.hidden = true;

  const sourceBanner = $("drawer-source-session-banner");
  if (sourceBanner) {
    sourceBanner.hidden = !pendingCreateFromSession.source_session_id;
    sourceBanner.textContent = pendingCreateFromSession.source_session_id
      ? "New task in Backlog, created from session " +
        pendingCreateFromSession.source_session_id +
        ". Saving creates the card in Backlog linked to this source session."
      : "New task in Backlog.";
  }

  stopLandingPoll();
  updateDrawerLandingRow(null);
  if ($("card-drawer").hidden) cardDrawerReturnFocusEl = document.activeElement;
  $("session-diff").textContent = "";
  $("drawer-output").textContent = "";
  $("card-drawer").hidden = false;
  const drawerBackdrop = $("card-drawer-backdrop");
  if (drawerBackdrop) drawerBackdrop.hidden = false;
  setCardDrawerBackgroundInert(true);
  document.body.classList.add("drawer-modal-open");
  resetCreateTaskButton();
  const titleEl = $("drawer-title");
  if (titleEl) titleEl.focus();
}

async function createTaskFromSession() {
  const activeSourceCard = activeSessionChatCard() || currentCard;
  if (!activeSourceCard || !activeSourceCard.session_id) {
    setMessage("No session to create a task from.");
    return;
  }
  const sourceCard = activeSourceCard;
  const sourceCardId = sourceCard.id;
  const sourceSessionId = sourceCard.session_id;
  const btn = $("session-viewer-create-task-btn");

  if (createTaskAbortController) {
    try { createTaskAbortController.abort(); } catch (e) { /* ignore */ }
    createTaskAbortController = null;
  }
  const generation = ++createTaskGeneration;
  const controller = new AbortController();
  createTaskAbortController = controller;
  if (btn) {
    btn.textContent = "Generating...";
    btn.disabled = false;
    btn.classList.add("generating");
    btn.title = "Generating a summary from the session… click to cancel";
  }

  try {
    // Transient generation only: this calls the board's session-generate
    // proxy, which uses POST /api/session/{id}/generate upstream. It never
    // sends a message (prompt) into the source session.
    const options = jsonOptions("POST", {});
    options.signal = controller.signal;
    const data = await fetchJson(
      `/api/cards/${sourceCardId}/session-generate`,
      options
    );
    if (generation !== createTaskGeneration || controller.signal.aborted) return;
    const title =
      (data && (data.title || data.name)) || "";
    let description = (data && (data.description || data.summary)) || "";
    if (!description && data && typeof data.text === "string" && !title) {
      description = data.text;
    }
    openNewCardForm({
      title: String(title || ""),
      description: String(description || ""),
      priority: (data && data.priority) || "medium",
      labels: data && data.labels,
      labelsText: data && Array.isArray(data.labels) && data.labels.length
        ? labelsToText(data.labels)
        : "",
      sourceCardId: (data && (data.source_card_id || data.card_id)) || sourceCardId,
      sourceSessionId:
        (data && (data.source_session_id || data.session_id)) || sourceSessionId,
      projectId: sourceCard.project_id || currentProjectId,
      model_provider_id: sourceCard.model_provider_id || sourceCard.provider_id || "",
      model_id: sourceCard.model_id || "",
      model_variant: sourceCard.model_variant || sourceCard.variant || "",
    });
  } catch (e) {
    if (
      generation !== createTaskGeneration ||
      controller.signal.aborted ||
      (e && e.name === "AbortError")
    ) {
      return;
    }
    // Failure falls back to manual entry in the same (blank) card form.
    setMessage(
      "Could not generate a task from this session (" + e.message +
      "). Enter the new task manually."
    );
    openNewCardForm({
      title: "",
      description: "",
      sourceCardId: sourceCardId,
      sourceSessionId: sourceSessionId,
      projectId: sourceCard.project_id || currentProjectId,
      model_provider_id: sourceCard.model_provider_id || sourceCard.provider_id || "",
      model_id: sourceCard.model_id || "",
      model_variant: sourceCard.model_variant || sourceCard.variant || "",
    });
  } finally {
    if (createTaskAbortController === controller) {
      createTaskAbortController = null;
    }
    if (generation === createTaskGeneration) {
      resetCreateTaskButton();
    }
  }
}

async function drawerAction(url, options, reload) {
  if (!currentCard) return;
  try {
    const data = await fetchJson(url, options);
    closeDrawer();
    if (reload !== false) await loadBoard(currentProjectId);
    return data;
  } catch (e) {
    setMessage("Action failed: " + e.message);
    return null;
  }
}

// ---------------------------------------------------------------- agents panel

async function loadAgents(projectId) {
  const pid = projectId || currentProjectId;
  if (!pid) return;
  const selectionGeneration = projectSelectionGeneration;
  const isCurrent = () =>
    selectionGeneration === projectSelectionGeneration &&
    !isAllProjectsView &&
    String(currentProjectId || "") === String(pid);
  let data;
  try {
    data = await fetchJson(`/api/projects/${pid}/agents`);
  } catch (e) {
    if (isCurrent()) setMessage("Failed to load agents: " + e.message);
    return;
  }
  // A late response for a previously selected project must not replace the
  // current project's agent panel or coordinator-chat agent choices.
  if (!isCurrent()) return;
  const agents = asArray(data, ["agents"]);
  // Remember this project's agents so the assigned-agent board filter can
  // offer them even for cards that are not currently on screen.
  agentsByProjectId[String(pid)] = agents;
  refreshBoardFilterControls();
  const builtins = (data && Array.isArray(data.builtins)) ? data.builtins : asArray(data, ["builtins"]);
  coordinatorChatBuiltins = builtins;

  const listEl = $("agents-list");
  listEl.innerHTML = "";
  for (const agent of agents) {
    listEl.appendChild(renderAgent(agent, pid));
  }
  if (agents.length === 0) {
    listEl.innerHTML = "<p>No custom agents yet.</p>";
  }
  const agentFiles = (data && Array.isArray(data.agent_files)) ? data.agent_files : [];
  for (const file of agentFiles) {
    if (file && file.status === "error") {
      const errEl = document.createElement("div");
      errEl.className = "agent-file-error";
      const slugText = file.slug || file.file_path || "agent file";
      errEl.textContent = slugText + ": " + (file.error || "failed to parse agent file");
      listEl.appendChild(errEl);
    }
  }

  const builtinsEl = $("builtins-list");
  builtinsEl.innerHTML = "";
  for (const builtin of builtins) {
    const div = document.createElement("div");
    div.className = "agent-profile";
    const nameSpan = document.createElement("span");
    nameSpan.textContent = (builtin.name || builtin.id || builtin.slug || "builtin") +
      (builtin.mode ? " (" + builtin.mode + ")" : "");
    const badge = document.createElement("span");
    badge.className = "badge agent-model-badge";
    const builtinProvider = builtin.provider_id || builtin.providerID;
    const builtinModel = builtin.model_id || builtin.modelID;
    badge.textContent =
      builtinProvider || builtinModel
        ? formatProviderModel(builtinProvider, builtinModel, builtin.variant)
        : "default model";
    div.append(nameSpan, document.createTextNode(" "), badge);
    builtinsEl.appendChild(div);
  }

  const opencodeAgents = (data && Array.isArray(data.opencode_agents)) ? data.opencode_agents : [];
  coordinatorChatOpencodeAgents = opencodeAgents;
  populateChatAgentSelect();
  const globalEl = $("global-agents-list");
  if (globalEl) {
    globalEl.innerHTML = "";
    const heading = document.createElement("h3");
    heading.textContent = "Global agents";
    globalEl.appendChild(heading);
    if (opencodeAgents.length === 0) {
      const empty = document.createElement("p");
      empty.textContent = "No global agents available.";
      globalEl.appendChild(empty);
    }
    for (const entry of opencodeAgents) {
      globalEl.appendChild(renderGlobalAgent(entry, pid));
    }
  }
}

function globalAgentModelLabel(entry) {
  if (!entry) return "default model";
  const model = entry.model;
  if (typeof model === "string" && model.trim()) return model;
  if (model && typeof model === "object") {
    const provider = model.providerID || model.providerId || model.provider_id;
    const modelId = model.id || model.modelID || model.modelId || model.model_id;
    if (provider || modelId) return formatProviderModel(provider, modelId, model.variant);
  }
  const provider = entry.provider_id || entry.providerID || entry.providerId;
  const modelId = entry.model_id || entry.modelID || entry.modelId;
  if (provider || modelId) return formatProviderModel(provider, modelId, entry.variant);
  return "default model";
}

function renderGlobalAgent(entry, projectId) {
  const box = document.createElement("div");
  box.className = "agent-profile";

  const title = document.createElement("strong");
  const slug = entry.id || entry.slug || "";
  title.textContent = entry.name || slug || "global agent";
  box.appendChild(title);

  const details = document.createElement("div");
  const bits = [];
  if (slug) bits.push(slug);
  if (entry.mode) bits.push("mode: " + entry.mode);
  if (entry.description) bits.push(entry.description);
  details.textContent = bits.join(" · ");
  box.appendChild(details);

  const modelBadge = document.createElement("span");
  modelBadge.className = "badge agent-model-badge";
  modelBadge.textContent = globalAgentModelLabel(entry);
  box.appendChild(modelBadge);

  return box;
}

function agentMaxConcurrentLabel(agent) {
  if (agent && agent.max_concurrent_unlimited === true) return "unlimited";
  const value = agent ? Number(agent.max_concurrent) : NaN;
  if (Number.isFinite(value)) {
    return value <= 0 ? "unlimited" : String(value);
  }
  return "unlimited";
}

function renderAgent(agent, projectId) {
  const box = document.createElement("div");
  box.className = "agent-profile";

  const title = document.createElement("strong");
  title.textContent = agent.slug || agent.name || agent.id;
  box.appendChild(title);

  if (agent.file_path) {
    const pathEl = document.createElement("div");
    pathEl.className = "agent-file-path";
    pathEl.textContent = agent.file_path;
    box.appendChild(pathEl);
  }
  if (agent.orphaned) {
    const orphanBadge = document.createElement("span");
    orphanBadge.className = "badge agent-source-orphaned";
    orphanBadge.textContent = "orphaned";
    box.appendChild(document.createTextNode(" "));
    box.appendChild(orphanBadge);
  }

  const details = document.createElement("div");
  const bits = [];
  if (agent.description) bits.push(agent.description);
  if (agent.mode) bits.push("mode: " + agent.mode);
  bits.push("max concurrent: " + agentMaxConcurrentLabel(agent));
  if (agent.provider_id || agent.model_id) {
    bits.push([agent.provider_id, agent.model_id].filter(Boolean).join("/"));
  }
  details.textContent = bits.join(" \u00b7 ");
  box.appendChild(details);

  const modelBadge = document.createElement("span");
  modelBadge.className = "badge agent-model-badge";
  modelBadge.textContent =
    agent.provider_id || agent.model_id
      ? formatProviderModel(agent.provider_id, agent.model_id, agent.variant)
      : "default model";
  box.appendChild(modelBadge);
  return box;
}

async function loadProvidersAndModels(projectId) {
  const pid = projectId || currentProjectId;
  if (!pid) return;
  const selectionGeneration = projectSelectionGeneration;
  // A newer call or project selection supersedes this one. The selection
  // generation also covers explicit card-project loads from the All-projects
  // drawer, where currentProjectId is not the card's project.
  const generation = ++providersModelsGeneration;
  const isCurrent = () =>
    generation === providersModelsGeneration &&
    selectionGeneration === projectSelectionGeneration;

  // Share only the in-flight request. A later call fetches fresh data rather
  // than reusing a resolved payload that may already be stale.
  let load = providersModelsInFlight.get(pid);
  if (!load) {
    load = Promise.allSettled([
      fetchJson(`/api/projects/${pid}/opencode/providers`)
        .then((data) => asArray(data, ["providers"])),
      fetchJson(`/api/projects/${pid}/opencode/models`)
        .then((data) => asArray(data, ["models"])),
    ]).then(([providersResult, modelsResult]) => ({
      providers: providersResult.status === "fulfilled" ? providersResult.value : null,
      models: modelsResult.status === "fulfilled" ? modelsResult.value : null,
    })).finally(() => {
      if (providersModelsInFlight.get(pid) === load) {
        providersModelsInFlight.delete(pid);
      }
    });
    providersModelsInFlight.set(pid, load);
  }

  try {
    const payload = await load;
    if (!isCurrent()) return;
    allProviders = payload.providers || [];
    allModels = payload.models || [];
  } catch (e) {
    if (!isCurrent()) return;
    allProviders = [];
    allModels = [];
  }
  // allProviders/allModels now feed the ticket-model picker only;
  // agents themselves are file-defined (no agent form to populate).
}

// ---------------------------------------------------------------- permissions inbox

function updateInboxCountBadge(badgeId, count) {
  const badge = $(badgeId);
  if (!badge) return;
  badge.textContent = String(count);
  badge.hidden = count === 0;
}

async function loadPermissions() {
  const listEl = $("permissions-list");
  if (!listEl) return;
  let data;
  try {
    data = await fetchJson("/api/opencode/permissions");
  } catch (e) {
    listEl.textContent = "Failed to load permissions: " + e.message;
    updateInboxCountBadge("permissions-count-badge", 0);
    latestPermissions = [];
    renderNotifications();
    return;
  }
  const permissions = asArray(data, ["permissions", "requests"]);
  latestPermissions = permissions;
  listEl.innerHTML = "";
  if (permissions.length === 0) {
    const empty = document.createElement("p");
    empty.textContent = "No pending permissions.";
    listEl.appendChild(empty);
    updateInboxCountBadge("permissions-count-badge", 0);
    renderNotifications();
    return;
  }
  for (const perm of permissions) {
    listEl.appendChild(renderPermission(perm));
  }
  updateInboxCountBadge("permissions-count-badge", permissions.length);
  renderNotifications();
}

function renderPermission(perm) {
  const box = document.createElement("div");
  box.className = "permission-request";
  const sessionID = perm.sessionID || perm.sessionId || perm.session_id || "";
  const requestId = perm.id || perm.requestID || perm.requestId || perm.request_id || "";
  box.dataset.sessionId = sessionID;
  box.dataset.requestId = requestId;
  const summary = perm.permission || perm.type || perm.action || perm.pattern || JSON.stringify(perm);
  const heading = document.createElement("div");
  heading.textContent = String(summary);
  box.appendChild(heading);
  const meta = document.createElement("div");
  meta.className = "badge";
  meta.textContent = "session " + sessionID + " · request " + requestId;
  box.appendChild(meta);
  const detail = document.createElement("pre");
  detail.className = "output";
  detail.textContent = JSON.stringify(perm, null, 2);
  box.appendChild(detail);

  const actions = document.createElement("div");
  actions.className = "actions";
  const replies = [["Once", "once"], ["Always", "always"], ["Reject", "reject"]];
  for (const [label, reply] of replies) {
    const btn = document.createElement("button");
    btn.type = "button";
    if (reply === "reject") btn.className = "danger";
    btn.textContent = label;
    btn.addEventListener("click", async () => {
      try {
        await fetchJson(`/api/opencode/permissions/${sessionID}/${requestId}/reply`,
          jsonOptions("POST", { reply: reply }));
        await loadPermissions();
      } catch (e) {
        setMessage("Failed to reply to permission: " + e.message);
      }
    });
    actions.appendChild(btn);
  }
  box.appendChild(actions);
  return box;
}

// ---------------------------------------------------------------- agent questions inbox

async function loadQuestions() {
  const listEl = $("questions-list");
  if (!listEl) return;
  let data;
  try {
    data = await fetchJson("/api/opencode/questions");
  } catch (e) {
    listEl.textContent = "Failed to load agent questions: " + e.message;
    updateInboxCountBadge("questions-count-badge", 0);
    latestQuestions = [];
    renderNotifications();
    return;
  }
  const questions = asArray(data, ["questions", "forms"]);
  latestQuestions = questions;
  listEl.innerHTML = "";
  if (questions.length === 0) {
    const empty = document.createElement("p");
    empty.textContent = "No pending agent questions.";
    listEl.appendChild(empty);
    updateInboxCountBadge("questions-count-badge", 0);
    renderNotifications();
    return;
  }
  for (const question of questions) {
    listEl.appendChild(renderQuestion(question));
  }
  updateInboxCountBadge("questions-count-badge", questions.length);
  renderNotifications();
}

function renderQuestion(question, options) {
  const inline = !!(options && options.inline);
  const box = document.createElement("div");
  box.className = "agent-question question-request";
  const sessionID = question.sessionID || question.sessionId || question.session_id || "";
  const requestId = question.id || question.requestID || question.requestId || "";
  box.dataset.sessionId = sessionID;
  box.dataset.requestId = requestId;

  const heading = document.createElement("div");
  const genericTitle = !question.title || question.title === "Questions";
  heading.textContent =
    "Agent question" + (genericTitle ? "" : ": " + question.title);
  box.appendChild(heading);
  const meta = document.createElement("div");
  meta.className = "badge question-badge";
  meta.textContent = "session " + sessionID + " · request " + requestId;
  box.appendChild(meta);

  // Normalise v2 form fields and legacy question items to {key, title, text, options}.
  const fields = [];
  if (Array.isArray(question.fields)) {
    for (const field of question.fields) {
      fields.push({
        key: field.key || "q" + fields.length,
        title: field.title || "",
        text: field.description || field.title || "",
        options: field.options || [],
      });
    }
  }
  if (fields.length === 0 && Array.isArray(question.questions)) {
    question.questions.forEach((q, i) => {
      fields.push({
        key: "q" + i,
        title: q.header || "",
        text: q.question || q.header || "",
        options: q.options || [],
      });
    });
  }
  if (fields.length === 0 && (question.question || question.description)) {
    fields.push({
      key: "q0",
      title: question.header || "",
      text: question.question || question.description || "",
      options: question.options || [],
    });
  }
  if (fields.length === 0) {
    fields.push({ key: "q0", title: "", text: question.title || "Pending question", options: [] });
  }

  const answerGetters = {};
  for (const field of fields) {
    const wrap = document.createElement("div");
    wrap.className = "agent-question-field";
    const label = document.createElement("div");
    label.textContent = [field.title, field.text].filter(Boolean).join(": ") || "Answer";
    wrap.appendChild(label);

    const options = (field.options || [])
      .map((o) =>
        typeof o === "string"
          ? { value: o, label: o }
          : {
              value: o.value || o.label || "",
              label:
                (o.label || o.value || "") +
                (o.description ? " — " + o.description : ""),
            }
      )
      .filter((o) => o.value);

    let selector = null;
    let customInput = null;
    if (options.length > 0) {
      selector = document.createElement("select");
      const emptyOpt = document.createElement("option");
      emptyOpt.value = "";
      emptyOpt.textContent = "(choose…)";
      selector.appendChild(emptyOpt);
      for (const option of options) {
        const opt = document.createElement("option");
        opt.value = option.value;
        opt.textContent = option.label;
        selector.appendChild(opt);
      }
      wrap.appendChild(selector);
      customInput = document.createElement("input");
      customInput.type = "text";
      customInput.placeholder = "Or type a custom answer…";
      wrap.appendChild(customInput);
    } else {
      selector = document.createElement("input");
      selector.type = "text";
      wrap.appendChild(selector);
    }
    box.appendChild(wrap);
    answerGetters[field.key] = () =>
      customInput && customInput.value.trim()
        ? customInput.value.trim()
        : String(selector.value || "").trim();
  }

  if (!inline) {
    const detail = document.createElement("pre");
    detail.className = "output";
    detail.textContent = JSON.stringify(question, null, 2);
    box.appendChild(detail);
  }

  const actions = document.createElement("div");
  actions.className = "actions";
  const answerBtn = document.createElement("button");
  answerBtn.type = "button";
  answerBtn.className = "question-answer-btn";
  answerBtn.textContent = "Answer";
  answerBtn.addEventListener("click", async () => {
    const answer = {};
    for (const [key, getValue] of Object.entries(answerGetters)) {
      const value = getValue();
      if (value) answer[key] = value;
    }
    if (Object.keys(answer).length === 0) {
      setMessage("Choose or type an answer to the agent question first.");
      return;
    }
    try {
      await fetchJson(`/api/opencode/questions/${sessionID}/${requestId}/reply`,
        jsonOptions("POST", { answer: answer }));
      setMessage("Answer sent to the agent.");
      await loadQuestions();
      const viewer = $("session-viewer");
      if (viewer && !viewer.hidden && lastSessionCardId) {
        await loadSessionMessages(lastSessionCardId).catch(() => {});
      }
      if (currentProjectId) await loadBoard(currentProjectId);
    } catch (e) {
      setMessage("Failed to answer agent question: " + e.message);
    }
  });
  actions.appendChild(answerBtn);
  box.appendChild(actions);
  return box;
}

// ---------------------------------------------------------------- notifications dropdown

function renderNotifications() {
  const listEl = $("notifications-list");
  const emptyEl = $("notifications-empty");
  if (!listEl) return;
  const board = currentBoard || allProjectsBoard || {};
  const items = buildNotifications({
    permissions: latestPermissions,
    questions: latestQuestions,
    reviewCards: reviewCardsFromBoard(board),
    allCards: allCardsOnBoard(board),
    projectNames: projectNameById,
  });
  listEl.textContent = "";
  for (const item of items) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "notification-item";
    btn.dataset.notificationType = item.type || "";
    if (item.cardId) btn.dataset.cardId = item.cardId;
    if (item.projectId) btn.dataset.projectId = item.projectId;
    if (item.sessionId) btn.dataset.sessionId = item.sessionId;
    if (item.requestId) btn.dataset.requestId = item.requestId;
    const typeEl = document.createElement("span");
    typeEl.className = "notification-type";
    typeEl.textContent = item.typeLabel;
    const summaryEl = document.createElement("span");
    summaryEl.className = "notification-summary";
    summaryEl.textContent = item.summary;
    const contextEl = document.createElement("span");
    contextEl.className = "notification-context";
    contextEl.textContent = item.context;
    btn.appendChild(typeEl);
    btn.appendChild(summaryEl);
    btn.appendChild(contextEl);
    btn.addEventListener("click", () => selectNotification(item));
    listEl.appendChild(btn);
  }
  updateInboxCountBadge("notifications-count-badge", items.length);
  if (emptyEl) emptyEl.hidden = items.length !== 0;
}

function selectNotification(item) {
  if (!item) return;
  const type = String(item.type || "").toLowerCase();
  closeNotifications();
  if (type === "permission" || type === "question") {
    const listId = type === "permission" ? "permissions-list" : "questions-list";
    const inboxId = type === "permission" ? "permissions-inbox" : "questions-inbox";
    const listEl = $(listId);
    const inboxEl = $(inboxId);
    let target = null;
    if (listEl) {
      const boxes = Array.from(listEl.querySelectorAll(".permission-request, .question-request"));
      for (const box of boxes) {
        const boxSession = String((box.dataset && box.dataset.sessionId) || "");
        const boxRequest = String((box.dataset && box.dataset.requestId) || "");
        const sessionOk = !item.sessionId || boxSession === String(item.sessionId);
        const requestOk = !item.requestId || boxRequest === String(item.requestId);
        if ((item.sessionId || item.requestId) && sessionOk && requestOk) {
          target = box;
          break;
        }
      }
      if (!target && boxes.length === 1) target = boxes[0];
    }
    if (inboxEl && typeof inboxEl.scrollIntoView === "function") {
      inboxEl.scrollIntoView({ behavior: "smooth", block: "start" });
    }
    if (target) {
      if (typeof target.scrollIntoView === "function") {
        target.scrollIntoView({ behavior: "smooth", block: "center" });
      }
      const focusable = target.querySelector("button, input, select, textarea") || target;
      if (focusable && typeof focusable.focus === "function") focusable.focus();
    }
    return;
  }
  if (type === "review") {
    const card = findCardById(item.cardId) || {
      id: item.cardId,
      title: item.cardTitle,
      ticket_key: item.ticketKey,
      project_id: item.projectId,
      session_id: item.sessionId,
    };
    openDrawer(card);
  }
}

function toggleNotifications() {
  const dropdown = $("notifications-dropdown");
  const btn = $("notifications-btn");
  if (!dropdown) return;
  const willOpen = !!dropdown.hidden;
  dropdown.hidden = !willOpen;
  if (btn) btn.setAttribute("aria-expanded", willOpen ? "true" : "false");
  if (willOpen) {
    renderNotifications();
    const first = dropdown.querySelector(".notification-item");
    if (first && typeof first.focus === "function") first.focus();
  }
}

function closeNotifications() {
  const dropdown = $("notifications-dropdown");
  const btn = $("notifications-btn");
  const wasOpen = !!(dropdown && !dropdown.hidden);
  if (dropdown) dropdown.hidden = true;
  if (btn) {
    btn.setAttribute("aria-expanded", "false");
    if (wasOpen && typeof btn.focus === "function") btn.focus();
  }
}

// ---------------------------------------------------------------- users (admin)

async function loadUsers() {
  let data;
  try {
    data = await fetchJson("/api/users");
  } catch (e) {
    setMessage("Failed to load users: " + e.message);
    return;
  }
  const users = asArray(data, ["users"]);
  const listEl = $("users-list");
  listEl.innerHTML = "";
  for (const user of users) {
    const li = document.createElement("li");
    li.className = "user-item";
    li.textContent = (user.name || "") + " <" + (user.email || "") + ">" +
      (user.is_admin ? " (admin)" : "");
    listEl.appendChild(li);
  }
}

// ---------------------------------------------------------------- first-run landing setup / project settings

let projectSettingsApprovalCardId = null;
let projectSettingsApprovalProjectId = null;

function activeLandingProjectId() {
  if (currentCard && currentCard.project_id) return currentCard.project_id;
  return currentProjectId;
}

async function startCardApproval(cardId) {
  const approveBtn = $("drawer-approve-btn");
  if (approveBtn) {
    approveBtn.disabled = true;
    approveBtn.textContent = "Merging…";
  }
  let res;
  let data = null;
  try {
    res = await fetch(`/api/cards/${cardId}/approve`, { method: "POST" });
    const text = await res.text();
    if (text) {
      try { data = JSON.parse(text); } catch (e) { data = text; }
    }
  } catch (e) {
    setMessage("Action failed: " + e.message);
    if (approveBtn) {
      approveBtn.disabled = false;
      approveBtn.textContent = "Approve";
    }
    return;
  }
  if (res.status === 202 || (data && data.status === "landing")) {
    setMessage("Merging started — merging branch and running tests…");
    if (currentCard && String(currentCard.id) === String(cardId)) {
      currentCard = {
        ...currentCard,
        landing_status: "landing",
        landing_branch: (data && data.landing_branch) || currentCard.landing_branch,
      };
      updateDrawerLandingRow(currentCard);
    }
    pollLanding(cardId);
    return;
  }
  if (res.status === 409) {
    if (currentCard && String(currentCard.id) === String(cardId)) {
      currentCard = { ...currentCard, landing_status: "landing" };
      updateDrawerLandingRow(currentCard);
    }
    setMessage("Merging in progress — merging ticket branch and running tests…");
    pollLanding(cardId);
    return;
  }
  if (!res.ok) {
    const msg = (data && data.error) || res.statusText || ("HTTP " + res.status);
    setMessage("Action failed: " + msg);
    if (approveBtn) {
      approveBtn.disabled = false;
      approveBtn.textContent = "Approve";
    }
    return;
  }
  // Immediate Done (no-worktree path): existing behaviour.
  closeDrawer();
  await loadBoard(currentProjectId);
}

// ---------------------------------------------------------------- wiring

function wireEvents() {
  renderChatTabs();
  initSessionInsightsUi();
  wireComposerStatusControls();
  const chatCommandPaletteEl = $("chat-command-palette");
  if (chatCommandPaletteEl) {
    chatCommandPaletteEl.addEventListener("keydown", (event) => {
      handleChatCommandPaletteKeydown(event);
    });
    const chatCommandPaletteSearchEl = $("chat-command-palette-search");
    if (chatCommandPaletteSearchEl) {
      chatCommandPaletteSearchEl.addEventListener("input", () => {
        chatCommandPaletteState.query = chatCommandPaletteSearchEl.value || "";
        chatCommandPaletteState.index = 0;
        const statusEl = $("chat-command-palette-status");
        if (statusEl) statusEl.textContent = "";
        renderChatCommandPalette();
      });
    }
    const chatCommandPaletteBackdropEl = $("chat-command-palette-backdrop");
    if (chatCommandPaletteBackdropEl) {
      chatCommandPaletteBackdropEl.addEventListener("click", () => {
        closeChatCommandPalette();
      });
    }
  }
  document.addEventListener("keydown", (event) => {
    if (
      (event.ctrlKey || event.metaKey) &&
      !event.altKey &&
      !event.shiftKey &&
      String(event.key || "").toLowerCase() === "p"
    ) {
      event.preventDefault();
      openChatCommandPalette(activeChatPaletteSurface());
      return;
    }
    if (!event.defaultPrevented) handleChatCommandPaletteKeydown(event);
  });
  const notificationsBtn = $("notifications-btn");
  if (notificationsBtn) {
    notificationsBtn.addEventListener("click", () => toggleNotifications());
  }
  document.addEventListener("click", (event) => {
    const dropdown = $("notifications-dropdown");
    if (!dropdown || dropdown.hidden) return;
    const target = event.target;
    if (target && typeof target.closest === "function" && target.closest("#notifications")) return;
    closeNotifications();
  });
  document.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") return;
    const dropdown = $("notifications-dropdown");
    if (dropdown && !dropdown.hidden) closeNotifications();
  });

  $("login-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    try {
      await fetchJson("/api/auth/login", jsonOptions("POST", {
        email: $("login-email").value.trim(),
        password: $("login-password").value,
      }));
      const ok = await init();
      if (!ok) await showAuthView();
    } catch (e) {
      setMessage("Login failed: " + e.message);
    }
  });

  $("bootstrap-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    try {
      await fetchJson("/api/auth/bootstrap", jsonOptions("POST", {
        name: $("bootstrap-name").value.trim(),
        email: $("bootstrap-email").value.trim(),
        password: $("bootstrap-password").value,
      }));
      const ok = await init();
      if (!ok) await showAuthView();
    } catch (e) {
      setMessage("Bootstrap failed: " + e.message);
    }
  });

  $("logout-btn").addEventListener("click", async () => {
    try { await fetch("/api/auth/logout", { method: "POST" }); } catch (e) { /* ignore */ }
    disconnectLive();
    currentUser = null;
    currentProjectId = null;
    projectSelectionGeneration += 1;
    isAllProjectsView = false;
    boardViewMode = "project";
    allProjectsBoard = null;
    clearBoardFilters({ skipRender: true });
    closeDrawer();
    await showAuthView();
  });

  $("sync-projects-btn").addEventListener("click", async () => {
    try {
      await fetchJson("/api/projects/sync", { method: "POST" });
      await loadProjects({ force: true });
    } catch (e) {
      setMessage("Sync failed: " + e.message);
    }
  });

  $("create-project-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    try {
      await fetchJson("/api/projects", jsonOptions("POST", {
        name: $("project-name").value.trim(),
        directory: $("project-directory").value.trim(),
      }));
      event.target.reset();
      await loadProjects({ force: true });
    } catch (e) {
      setMessage("Failed to create project: " + e.message);
    }
  });

  const projectSettingsForm = $("project-settings-form");
  if (projectSettingsForm) {
    projectSettingsForm.addEventListener("submit", saveProjectSettings);
  }
  const projectSettingsCogBtn = $("project-settings-cog-btn");
  if (projectSettingsCogBtn) {
    projectSettingsCogBtn.addEventListener("click", () => openProjectSettingsModal());
  }
  const projectSettingsCloseBtn = $("project-settings-close-btn");
  if (projectSettingsCloseBtn) {
    projectSettingsCloseBtn.addEventListener("click", closeProjectSettingsModal);
  }
  const projectSettingsBackdrop = $("project-settings-backdrop");
  if (projectSettingsBackdrop) {
    projectSettingsBackdrop.addEventListener("click", closeProjectSettingsModal);
  }
  const workflowSetupConfigureBtn = $("workflow-setup-configure-btn");
  if (workflowSetupConfigureBtn) {
    workflowSetupConfigureBtn.addEventListener("click", () => openProjectSettingsModal());
  }
  const workflowSetupDefaultsBtn = $("workflow-setup-defaults-btn");
  if (workflowSetupDefaultsBtn) {
    workflowSetupDefaultsBtn.addEventListener("click", useWorkflowDefaults);
  }
  const projectSettingsDefaultsBtn = $("project-settings-defaults-btn");
  if (projectSettingsDefaultsBtn) {
    projectSettingsDefaultsBtn.addEventListener("click", useProjectSettingsDefaults);
  }

  $("tick-now-btn").addEventListener("click", async () => {
    try {
      await fetchJson("/api/coordinator/tick", { method: "POST" });
      await loadCoordinatorStatus();
      if (currentProjectId || isAllProjectsView) await loadBoard(currentProjectId);
    } catch (e) {
      setMessage("Coordinator tick failed: " + e.message);
    }
  });

  const coordinatorChatForm = $("coordinator-chat-form");
  if (coordinatorChatForm) {
    coordinatorChatForm.addEventListener("submit", async (event) => {
      event.preventDefault();
      await submitCoordinatorChatForm();
    });
  }
  const coordinatorChatInputEl = $("coordinator-chat-input");
  if (coordinatorChatInputEl) {
    bindChatComposerKeys(coordinatorChatInputEl, () => { submitCoordinatorChatForm(); }, (e) => handleChatComposerMenuKeydown("coordinator", e), "coordinator");
    coordinatorChatInputEl.addEventListener("keydown", (e) => { handleChatShellModeEscape("coordinator", e); });
    const coordinatorChatHint = $("coordinator-chat-hint");
    if (coordinatorChatHint) coordinatorChatHint.textContent = "Enter to send · Shift+Enter for a new line · Shift+Tab cycle agent · Ctrl+P command palette";
    coordinatorChatInputEl.addEventListener("input", saveCoordinatorDraft);
    coordinatorChatInputEl.addEventListener("input", () => { updateChatComposerMenu("coordinator"); });
    coordinatorChatInputEl.addEventListener("blur", () => hideChatComposerMenu("coordinator"));
    coordinatorChatInputEl.addEventListener("paste", async (event) => {
      const items = (event.clipboardData && event.clipboardData.items) || [];
      const pastedFiles = Array.from(items)
        .filter((item) => item.kind === "file")
        .map((item) => item.getAsFile())
        .filter(Boolean);
      if (pastedFiles.length === 0) return;
      event.preventDefault();
      await handleChatAttachmentSelection(pastedFiles);
    });
    if (coordinatorChatForm) bindChatComposerDrop(coordinatorChatForm, handleChatAttachmentSelection);
    renderCoordinatorChatQueue();
    updateCoordinatorComposerState();
    applyChatShellModeUi("coordinator");
  }

  const coordinatorChatToggleBtn = $("coordinator-chat-toggle-btn");
  if (coordinatorChatToggleBtn) {
    coordinatorChatToggleBtn.addEventListener("click", () => {
      const wrap = $("coordinator-chat-body-wrap");
      if (!wrap) return;
      wrap.hidden = !wrap.hidden;
      const section = $("coordinator-chat-section");
      if (section) section.classList.toggle("chat-collapsed", wrap.hidden);
      const frame = $("chat-frame");
      if (frame) frame.classList.toggle("chat-collapsed", wrap.hidden);
      coordinatorChatToggleBtn.textContent = wrap.hidden ? "Show chat" : "Hide chat";
      coordinatorChatToggleBtn.setAttribute("aria-expanded", wrap.hidden ? "false" : "true");
    });
  }

  // Resizable top chat frame: drag (or keyboard-adjust) the handle at the
  // bottom edge of the frame to make it taller/shorter; the chosen height
  // persists in localStorage across reloads. Double-clicking the handle
  // resets the default height.
  function initCoordinatorChatResize() {
    const frame = $("chat-frame");
    const section = $("coordinator-chat-section");
    const handle = $("coordinator-chat-resize-handle");
    const target = frame || section;
    if (!target || !handle) return;
    const STORAGE_KEY = "opencode-board-coordinator-chat-height";
    const MIN_HEIGHT = 200;
    const DEFAULT_HEIGHT = 420;
    const maxHeight = () => Math.max(MIN_HEIGHT, Math.floor(window.innerHeight * 0.85));
    const clampHeight = (height) =>
      Math.min(maxHeight(), Math.max(MIN_HEIGHT, Math.round(height)));
    function applyHeight(height, persist) {
      const clamped = clampHeight(height);
      target.style.setProperty("--chat-frame-height", `${clamped}px`);
      handle.setAttribute("aria-valuemax", String(maxHeight()));
      handle.setAttribute("aria-valuenow", String(clamped));
      if (persist) {
        try { localStorage.setItem(STORAGE_KEY, String(clamped)); } catch (e) { /* storage unavailable */ }
      }
      return clamped;
    }
    let stored = null;
    try { stored = localStorage.getItem(STORAGE_KEY); } catch (e) { stored = null; }
    const storedHeight = stored ? Number(stored) : NaN;
    applyHeight(Number.isFinite(storedHeight) ? storedHeight : DEFAULT_HEIGHT, false);

    let dragging = false;
    let dragStartY = 0;
    let dragStartHeight = 0;
    const targetHeight = () =>
      target.getBoundingClientRect ? target.getBoundingClientRect().height : target.offsetHeight || DEFAULT_HEIGHT;
    handle.addEventListener("pointerdown", (event) => {
      if (event.button !== undefined && event.button !== 0) return;
      dragging = true;
      dragStartY = event.clientY;
      dragStartHeight = targetHeight();
      handle.classList.add("chat-resize-dragging");
      if (handle.setPointerCapture) {
        try { handle.setPointerCapture(event.pointerId); } catch (e) { /* ignore */ }
      }
      event.preventDefault();
    });
    handle.addEventListener("pointermove", (event) => {
      if (!dragging) return;
      applyHeight(dragStartHeight + (event.clientY - dragStartY), false);
    });
    const endDrag = (event) => {
      if (!dragging) return;
      dragging = false;
      handle.classList.remove("chat-resize-dragging");
      if (handle.releasePointerCapture && event && event.pointerId !== undefined) {
        try { handle.releasePointerCapture(event.pointerId); } catch (e) { /* ignore */ }
      }
      applyHeight(targetHeight(), true);
    };
    handle.addEventListener("pointerup", endDrag);
    handle.addEventListener("pointercancel", endDrag);
    handle.addEventListener("dblclick", () => applyHeight(DEFAULT_HEIGHT, true));
    handle.addEventListener("keydown", (event) => {
      const current = targetHeight();
      const step = event.shiftKey ? 48 : 16;
      let next = null;
      if (event.key === "ArrowDown") next = current + step;
      else if (event.key === "ArrowUp") next = current - step;
      else if (event.key === "PageDown") next = current + 80;
      else if (event.key === "PageUp") next = current - 80;
      else if (event.key === "Home") next = MIN_HEIGHT;
      else if (event.key === "End") next = maxHeight();
      else return;
      event.preventDefault();
      applyHeight(next, true);
    });
  }
  initCoordinatorChatResize();
  const coordinatorJumpBtn = $("coordinator-chat-jump-latest");
  if (coordinatorJumpBtn) {
    coordinatorJumpBtn.addEventListener("click", () => {
      const el = $("coordinator-chat-messages");
      chatShellScrollToBottom(el);
      setChatJumpLatestVisible("coordinator-chat-jump-latest", false);
    });
  }

  // Find-in-transcript on both live chat surfaces (the template clone gets
  // the session ids through SESSION_CHAT_ID_MAP).
  bindChatFind("coordinator-chat-messages", "coordinator-chat");
  bindChatFind("session-viewer-body", "session-viewer");

  const coordinatorChatInterruptBtn = $("coordinator-chat-interrupt-btn");
  if (coordinatorChatInterruptBtn) {
    coordinatorChatInterruptBtn.addEventListener("click", async () => {
      if (!currentProjectId || isAllProjectsView) return;
      const pid = currentProjectId;
      try {
        await fetchJson(
          `/api/projects/${pid}/coordinator-chat/interrupt`,
          jsonOptions("POST", {})
        );
        if (coordinatorChatIsCurrent(pid)) setMessage("Coordinator Chat interrupted.");
        // Interrupting a pending (still-running) turn ends its busy
        // state directly instead of waiting for a reconciler event
        // that a stopped, text-less turn may never publish.
        if (coordinatorChatPendingTurn && coordinatorChatIsCurrent(pid)) {
          coordinatorChatPendingTurn = false;
          coordinatorChatSendInFlight = false;
          coordinatorChatPendingTurnId = null;
          coordinatorChatInboxItems = [];
          clearCoordinatorChatProvisional();
          setCoordinatorChatStatus(false);
          setCoordinatorChatInterruptVisible(false);
          renderCoordinatorChatQueue();
          updateCoordinatorComposerState();
          await loadCoordinatorChat(pid).catch(() => {});
          if (coordinatorChatQueue.length > 0) {
            const next = coordinatorChatQueue.shift();
            saveCoordinatorChatQueue();
            renderCoordinatorChatQueue();
            await sendCoordinatorChatMessage(next.message, next.files, next);
          }
        }
      } catch (e) {
        if (coordinatorChatIsCurrent(pid)) {
          setMessage("Failed to interrupt Coordinator Chat: " + e.message);
        }
      }
    });
  }

  const chatAttachInput = $("chat-attach-input");
  if (chatAttachInput) {
    chatAttachInput.addEventListener("change", async (event) => {
      await handleChatAttachmentSelection(event.target.files);
      event.target.value = "";
    });
  }

  const coordinatorChatMessagesEl = $("coordinator-chat-messages");
  if (coordinatorChatMessagesEl) {
    coordinatorChatMessagesEl.addEventListener("scroll", () => {
      nearBottom =
        coordinatorChatMessagesEl.scrollHeight -
          coordinatorChatMessagesEl.scrollTop -
          coordinatorChatMessagesEl.clientHeight <
        80;
      if (nearBottom) setChatJumpLatestVisible("coordinator-chat-jump-latest", false);
    });
    bindTranscriptKeyboard(coordinatorChatMessagesEl, "coordinator-chat-jump-latest");
    // Subtask/task child-session links from coordinator chat (delegated:
    // transcript nodes are patched/replaced by polls). Opens the shared
    // session viewer by session id — coordinator state is preserved.
    coordinatorChatMessagesEl.addEventListener("click", (event) => {
      const target = event.target;
      const btn = target && typeof target.closest === "function"
        ? target.closest("[data-child-session-id]")
        : null;
      if (btn) {
        event.preventDefault();
        openSessionById(btn.dataset.childSessionId || btn.getAttribute("data-child-session-id"));
      }
    });
  }

  // Copy buttons on fenced code blocks (delegated: transcripts re-render).
  document.addEventListener("click", async (event) => {
    const target = event.target;
    const btn = target && target.closest ? target.closest(".sv-code-copy") : null;
    if (!btn) return;
    const block = btn.closest(".sv-code-block");
    const codeEl = block ? block.querySelector("pre.sv-code code") : null;
    try {
      await copyTextToClipboard(codeEl ? codeEl.textContent : "");
      btn.textContent = "Copied";
      btn.classList.add("is-copied");
    } catch (e) {
      btn.textContent = "Copy failed";
    }
    setTimeout(() => {
      btn.textContent = "Copy";
      btn.classList.remove("is-copied");
    }, 1200);
  });

  const coordinatorChatSessionSelect = $("coordinator-chat-session-select");
  if (coordinatorChatSessionSelect) {
    coordinatorChatSessionSelect.addEventListener("change", async (event) => {
      await activateCoordinatorChatSession(event.target.value || "");
    });
  }

  const coordinatorChatSessionFilterInput = $("coordinator-chat-session-filter");
  if (coordinatorChatSessionFilterInput) {
    coordinatorChatSessionFilterInput.addEventListener("input", (event) => {
      coordinatorChatSessionFilter = event.target.value || "";
      populateCoordinatorChatSessionSelect(
        coordinatorChatSessions,
        activeCoordinatorSessionId
      );
    });
  }

  const coordinatorChatSessionRenameBtn = $("coordinator-chat-session-rename-btn");
  if (coordinatorChatSessionRenameBtn) {
    coordinatorChatSessionRenameBtn.addEventListener("click", async () => {
      await renameCoordinatorChatSession(activeCoordinatorSessionId);
    });
  }

  const coordinatorChatSessionArchiveBtn = $("coordinator-chat-session-archive-btn");
  if (coordinatorChatSessionArchiveBtn) {
    coordinatorChatSessionArchiveBtn.addEventListener("click", async () => {
      await archiveCoordinatorChatSession(activeCoordinatorSessionId);
    });
  }

  // "New session" (formerly "Clear chat"): starts a fresh coordinator
  // session instead of deleting history — the current conversation is
  // archived and stays reachable from the Session selector above.
  const coordinatorChatClearBtn = $("coordinator-chat-clear-btn");
  if (coordinatorChatClearBtn) {
    coordinatorChatClearBtn.addEventListener("click", async () => {
      if (!currentProjectId || isAllProjectsView) {
        setMessage("Select a project first (Coordinator Chat is per-project, not available in the All projects view).");
        return;
      }
      if (coordinatorChatSendInFlight) {
        setMessage("Wait for the current Coordinator Chat message to finish before starting a new session.");
        return;
      }
      if (!confirm("Start a new coordinator session? The current conversation will be kept — switch back to it anytime from the Session selector above.")) return;
      const pid = currentProjectId;
      stashCoordinatorDraftAndClearComposer();
      resetChatStreamCaches("coordinator");
      clearCoordinatorChatProvisional();
      try {
        await fetchJson(
          `/api/projects/${pid}/coordinator-chat/sessions`,
          jsonOptions("POST", {})
        );
        if (!coordinatorChatIsCurrent(pid)) return;
        await loadCoordinatorChat(pid);
        if (coordinatorChatIsCurrent(pid)) setMessage("Started a new Coordinator Chat session.");
      } catch (e) {
        if (!coordinatorChatIsCurrent(pid)) return;
        setMessage("Failed to start a new Coordinator Chat session: " + e.message);
        await loadCoordinatorChat(pid).catch(() => {});
      }
    });
  }

  const chatProviderSelect = $("chat-provider-select");
  if (chatProviderSelect) {
    chatProviderSelect.addEventListener("change", (event) => {
      populateChatModelSelect(event.target.value, "");
      updateComposerStatus();
    });
  }

  const chatModelSaveBtn = $("chat-model-save-btn");
  if (chatModelSaveBtn) {
    chatModelSaveBtn.addEventListener("click", async () => {
      if (!currentProjectId || isAllProjectsView) {
        setMessage("Select a project first.");
        return;
      }
      const providerEl = $("chat-provider-select");
      const modelEl = $("chat-model-select");
      const variantEl = $("chat-variant-input");
      const providerId = providerEl ? providerEl.value.trim() : "";
      const modelId = modelEl ? modelEl.value.trim() : "";
      const variant = variantEl ? variantEl.value.trim() : "";
      const agentEl = $("chat-agent-select");
      const agentSlug = agentEl ? agentEl.value.trim() : "";
      const pid = currentProjectId;
      try {
        const settings = await fetchJson(
          `/api/projects/${pid}/coordinator-chat/settings`,
          jsonOptions("PUT", {
            provider_id: providerId || null,
            model_id: modelId || null,
            variant: variant || null,
            agent_slug: agentSlug || null,
          })
        );
        if (!coordinatorChatIsCurrent(pid)) return;
        if (settings && typeof settings === "object") {
          populateChatProviderSelect(settings.provider_id || "");
          populateChatModelSelect(settings.provider_id || "", settings.model_id || "");
          if (variantEl) variantEl.value = settings.variant || "";
          if ("agent_slug" in settings) populateChatAgentSelect(settings.agent_slug || "");
          updateComposerStatus();
        }
        setMessage("Coordinator Chat model saved.");
      } catch (e) {
        if (coordinatorChatIsCurrent(pid)) {
          setMessage("Failed to save Coordinator Chat model: " + e.message);
        }
      }
    });
  }

  $("refresh-permissions-btn").addEventListener("click", loadPermissions);
  $("refresh-questions-btn").addEventListener("click", loadQuestions);

  const permissionsBadgeEl = $("permissions-count-badge");
  if (permissionsBadgeEl) {
    permissionsBadgeEl.addEventListener("click", () => {
      const sectionEl = $("permissions-inbox");
      if (sectionEl) sectionEl.scrollIntoView({ behavior: "smooth", block: "start" });
    });
  }
  const questionsBadgeEl = $("questions-count-badge");
  if (questionsBadgeEl) {
    questionsBadgeEl.addEventListener("click", () => {
      const sectionEl = $("questions-inbox");
      if (sectionEl) sectionEl.scrollIntoView({ behavior: "smooth", block: "start" });
    });
  }

  // Board search + label/agent filters (client-side).
  const boardSearchEl = $("board-search");
  if (boardSearchEl) {
    boardSearchEl.addEventListener("input", (event) => {
      onBoardSearchInput(event.target.value);
    });
    boardSearchEl.addEventListener("keydown", (event) => {
      if (event.key === "Escape") {
        event.target.value = "";
        setBoardFilterText("");
        if (currentBoard) renderBoard(currentBoard);
      }
    });
  }
  const boardAgentFilterEl = $("board-agent-filter");
  if (boardAgentFilterEl) {
    boardAgentFilterEl.addEventListener("change", (event) => {
      setAgentFilter(event.target.value || "");
    });
  }
  const boardLabelFiltersEl = $("board-label-filters");
  if (boardLabelFiltersEl) {
    // Delegation: label chips are rebuilt by renderLabelFilterChips().
    boardLabelFiltersEl.addEventListener("click", (event) => {
      const chip =
        event.target && event.target.closest ? event.target.closest("[data-label]") : null;
      if (!chip) return;
      const label = chip.getAttribute("data-label") || chip.dataset.label || "";
      if (!label) return;
      toggleLabelFilter(label);
    });
  }
  const clearBoardFiltersBtn = $("clear-board-filters-btn");
  if (clearBoardFiltersBtn) {
    clearBoardFiltersBtn.addEventListener("click", () => {
      if (clearBoardFilters()) {
        setMessage("Filters cleared.");
      }
    });
  }
  const boardSortFieldEl = $("board-sort-field");
  if (boardSortFieldEl) {
    boardSortFieldEl.addEventListener("change", (event) => {
      setBoardSort(event.target.value || "", "");
    });
  }
  const boardSortDirectionBtn = $("board-sort-direction-btn");
  if (boardSortDirectionBtn) {
    boardSortDirectionBtn.addEventListener("click", () => {
      if (!boardSortField) {
        renderBoardSortControls();
        return;
      }
      const nextDirection = boardSortDirection === "asc" ? "desc" : "asc";
      setBoardSort(boardSortField, nextDirection);
    });
  }
  const boardSortResetBtn = $("board-sort-reset-btn");
  if (boardSortResetBtn) {
    boardSortResetBtn.addEventListener("click", () => {
      if (clearBoardSort()) {
        setMessage("Sort cleared — showing manual order.");
      }
    });
  }

  const allProjectsBtn = $("all-projects-btn");
  if (allProjectsBtn) {
    allProjectsBtn.addEventListener("click", () => {
      selectAllProjects();
    });
  }

  const agentsSyncBtn = $("agents-sync-btn");
  if (agentsSyncBtn) {
    agentsSyncBtn.addEventListener("click", async () => {
      const pid = currentProjectId;
      if (!pid) {
        setMessage("Select a project first before syncing agents.");
        return;
      }
      try {
        await fetchJson(`/api/projects/${pid}/agents/sync`, jsonOptions("POST", {}));
        await loadAgents(pid);
      } catch (e) {
        setMessage("Failed to sync agents: " + e.message);
      }
    });
  }

  $("toggle-agents-btn").addEventListener("click", () => {
    if (isAllProjectsView) {
      setMessage("Select a project first — agents are managed per project, not in the All projects view.");
      return;
    }
    const panel = $("agents-panel");
    panel.hidden = !panel.hidden;
    if (!panel.hidden && currentProjectId) {
      loadAgents(currentProjectId);
      loadProvidersAndModels(currentProjectId);
    }
  });

  $("create-user-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    try {
      await fetchJson("/api/users", jsonOptions("POST", {
        email: $("user-email").value.trim(),
        name: $("user-name").value.trim(),
        password: $("user-password").value,
      }));
      event.target.reset();
      await loadUsers();
    } catch (e) {
      setMessage("Failed to create user: " + e.message);
    }
  });

  // Ticket-model picker in the card drawer: selecting a provider filters
  // the model choices; the manual inputs mirror the selects (as in the
  // agent form) so a provider/model can also be typed.
  const drawerProviderSelect = $("drawer-provider-select");
  if (drawerProviderSelect) {
    drawerProviderSelect.addEventListener("change", (event) => {
      const manual = $("drawer-model-provider");
      if (manual) manual.value = event.target.value;
      const currentModel = drawerTicketModelValues();
      populateDrawerModelSelect(event.target.value, currentModel.model_id);
      updateDrawerModelPreview();
    });
  }
  const drawerPinnedAgentSelect = $("drawer-pinned-agent");
  if (drawerPinnedAgentSelect) {
    drawerPinnedAgentSelect.addEventListener("change", () => {
      updateDrawerPinnedAgentHint({
        isNewCard: !!pendingCreateFromSession && !currentCard,
      });
    });
  }
  const drawerModelSelect = $("drawer-model-select");
  if (drawerModelSelect) {
    drawerModelSelect.addEventListener("change", (event) => {
      const manual = $("drawer-model");
      if (manual) manual.value = event.target.value;
      updateDrawerModelPreview();
    });
  }
  for (const id of ["drawer-model-provider", "drawer-model", "drawer-model-variant"]) {
    const el = $(id);
    if (!el) continue;
    el.addEventListener("input", () => {
      if (id === "drawer-model-provider") {
        populateDrawerModelSelect(el.value.trim(), drawerTicketModelValues().model_id);
      }
      updateDrawerModelPreview();
    });
    el.addEventListener("change", updateDrawerModelPreview);
  }
  // Drawer buttons.
  $("drawer-close-btn").addEventListener("click", closeDrawer);
  const cardDrawerBackdrop = $("card-drawer-backdrop");
  if (cardDrawerBackdrop) {
    cardDrawerBackdrop.addEventListener("click", closeDrawer);
  }

  // Description editor Write/Preview tabs.
  const descWriteTab = $("drawer-description-write-tab");
  if (descWriteTab) {
    descWriteTab.addEventListener("click", () => setDescriptionEditorMode("write"));
  }
  const descPreviewTab = $("drawer-description-preview-tab");
  if (descPreviewTab) {
    descPreviewTab.addEventListener("click", () => setDescriptionEditorMode("preview"));
  }
  const descTextarea = $("drawer-description");
  if (descTextarea) {
    descTextarea.addEventListener("input", () => {
      renderDescriptionPreview();
      updateDrawerChecklistProgress();
    });
  }
  // Clickable checklist checkboxes in the preview (event delegation, so
  // re-rendered previews stay wired): toggling persists back into the
  // saved Markdown description.
  const descPreview = $("drawer-description-preview");
  if (descPreview) {
    descPreview.addEventListener("change", (event) => {
      const target = event.target;
      if (!target || !target.classList || !target.classList.contains("checklist-checkbox")) return;
      const idx = Number(target.getAttribute("data-checklist-index"));
      if (Number.isNaN(idx)) return;
      toggleChecklistItem(idx, target.checked, target);
    });
  }

  $("drawer-save-btn").addEventListener("click", async () => {
    if (pendingCreateFromSession) {
      // Create mode ("Create task from this session"): saving creates a new
      // card. No list_id is sent, so the board creates it in Backlog,
      // linked to the source session via source_session_id.
      const title = $("drawer-title").value.trim();
      if (!title) {
        setMessage("Title is required.");
        return;
      }
      const projectId =
        pendingCreateFromSession.project_id || currentProjectId;
      if (!projectId) {
        setMessage("Select a project first.");
        return;
      }
      try {
        const created = await fetchJson("/api/cards", jsonOptions("POST", {
          project_id: projectId,
          title: title,
          description: $("drawer-description").value,
          priority: $("drawer-priority").value,
          labels: parseCommaList($("drawer-labels").value),
          pinned_agent_id: $("drawer-pinned-agent").value || null,
          ...drawerTicketModelPayload(),
          source_session_id: pendingCreateFromSession.source_session_id,
          source_card_id: pendingCreateFromSession.source_card_id,
        }));
        closeDrawer();
        await loadBoard(currentProjectId);
        if (created && created.id) {
          highlightCreatedCard(created.id);
          // Open the new card so its linked source session is visible.
          setTimeout(() => { openDrawer(created); }, 0);
        }
      } catch (e) {
        setMessage("Failed to create card: " + e.message);
      }
      return;
    }
    if (!currentCard) return;
    const id = currentCard.id;
    try {
      await fetchJson(`/api/cards/${id}`, jsonOptions("PATCH", {
        title: $("drawer-title").value.trim(),
        description: $("drawer-description").value,
        priority: $("drawer-priority").value,
        labels: parseCommaList($("drawer-labels").value),
        pinned_agent_id: $("drawer-pinned-agent").value || null,
        ...drawerTicketModelPayload(),
      }));
      closeDrawer();
      await loadBoard(currentProjectId);
    } catch (e) {
      setMessage("Failed to save card: " + e.message);
    }
  });

  $("drawer-delete-btn").addEventListener("click", async () => {
    if (!currentCard) return;
    if (!confirm("Delete this card?")) return;
    const id = currentCard.id;
    try {
      await fetchJson(`/api/cards/${id}`, { method: "DELETE" });
      closeDrawer();
      await loadBoard(currentProjectId);
    } catch (e) {
      setMessage("Failed to delete card: " + e.message);
    }
  });

  $("drawer-approve-btn").addEventListener("click", async () => {
    if (!currentCard) return;
    const cardId = currentCard.id;
    const pid = activeLandingProjectId();
    if (pid) {
      try {
        const setup = await fetchJson(`/api/projects/${pid}/landing-setup`);
        if (setup && setup.landing_setup && setup.landing_setup.prompt_required) {
          await openProjectSettingsModal("approve", cardId);
          return;
        }
      } catch (e) {
        // Fall through to approval; the backend still records the
        // first-run prompt/acknowledgement when settings are unavailable.
      }
    }
    await startCardApproval(cardId);
  });

  async function submitLandingChoice(payload) {
    if (!currentCard) return;
    const cardId = currentCard.id;
    try {
      const res = await fetch(`/api/cards/${cardId}/landing-choice`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      const text = await res.text();
      let data = null;
      if (text) {
        try { data = JSON.parse(text); } catch (e) { data = text; }
      }
      if (!res.ok) {
        const msg = (data && data.error) || res.statusText || ("HTTP " + res.status);
        setMessage("Merge choice failed: " + msg);
        return;
      }
      if (res.status === 202 || (data && data.status === "landing")) {
        setMessage("Merge choice saved — merging started…");
        if (currentCard && String(currentCard.id) === String(cardId)) {
          currentCard = { ...currentCard, landing_status: "landing" };
          updateDrawerLandingRow(currentCard);
        }
        pollLanding(cardId);
        return;
      }
      // Cancel path returns the updated card.
      if (data && typeof data === "object") currentCard = data;
      updateDrawerLandingRow(currentCard);
      await loadComments(currentCard);
      await loadBoard(currentProjectId);
      setMessage("Merging cancelled — card stays in Review.");
    } catch (e) {
      setMessage("Merge choice failed: " + e.message);
    }
  }

  const landingChoiceBtn = $("drawer-landing-choice-btn");
  if (landingChoiceBtn) {
    landingChoiceBtn.addEventListener("click", async () => {
      const strategyEl = $("drawer-landing-strategy");
      const testEl = $("drawer-landing-test-command");
      const strategy = strategyEl ? strategyEl.value : "merge";
      const testCommand = testEl ? testEl.value.trim() : "";
      const customCommand = ($("drawer-landing-custom-command")?.value || "").trim();
      const payload = { strategy };
      if (testCommand && strategy !== "mark-done-only" && strategy !== "custom" && strategy !== "pr-only") {
        payload.test_commands = [testCommand];
      }
      if (customCommand && (strategy === "custom" || strategy === "pr-only")) {
        if (strategy === "pr-only") payload.pr_command = customCommand;
        else payload.custom_command = customCommand;
      }
      await submitLandingChoice(payload);
    });
  }
  const landingCancelBtn = $("drawer-landing-cancel-btn");
  if (landingCancelBtn) {
    landingCancelBtn.addEventListener("click", async () => {
      await submitLandingChoice({ cancel: true });
    });
  }

  $("drawer-retry-btn").addEventListener("click", () => {
    if (!currentCard) return;
    drawerAction(`/api/cards/${currentCard.id}/retry`, { method: "POST" });
  });

  $("drawer-interrupt-btn").addEventListener("click", () => {
    if (!currentCard) return;
    drawerAction(`/api/cards/${currentCard.id}/interrupt`, { method: "POST" });
  });

  $("drawer-request-changes-btn").addEventListener("click", () => {
    if (!currentCard) return;
    const feedback = prompt("What changes are requested?");
    if (feedback === null || !feedback.trim()) return;
    const includeEl = $("drawer-include-comments");
    const include_comments = includeEl ? includeEl.checked : false;
    drawerAction(`/api/cards/${currentCard.id}/request-changes`,
      jsonOptions("POST", { feedback: feedback.trim(), include_comments }));
  });

  const commentForm = $("drawer-comment-form");
  if (commentForm) {
    commentForm.addEventListener("submit", async (event) => {
      event.preventDefault();
      if (!currentCard) return;
      const bodyEl = $("drawer-comment-body");
      const body = bodyEl ? bodyEl.value.trim() : "";
      if (!body) return;
      try {
        await fetchJson(`/api/cards/${currentCard.id}/comments`, jsonOptions("POST", { body }));
        if (bodyEl) bodyEl.value = "";
        await loadComments(currentCard);
      } catch (e) {
        setMessage("Failed to add comment: " + e.message);
      }
    });
  }

  const linkForm = $("drawer-link-form");
  if (linkForm) {
    linkForm.addEventListener("submit", async (event) => {
      event.preventDefault();
      if (!currentCard) return;
      const targetEl = $("drawer-link-target");
      const relationEl = $("drawer-link-relation");
      const errorEl = $("drawer-link-error");
      const target = targetEl ? targetEl.value.trim() : "";
      const relation = relationEl ? relationEl.value.trim() : "";
      const showLinkError = (msg) => {
        if (errorEl) {
          errorEl.textContent = msg;
          errorEl.hidden = !msg;
        }
        if (msg) setMessage(msg);
      };
      if (!target || !relation) {
        showLinkError("Enter a target ticket key or card id and a relation.");
        return;
      }
      showLinkError("");
      try {
        await fetchJson(
          `/api/cards/${currentCard.id}/links`,
          jsonOptions("POST", { relation: relation, target: target })
        );
        if (targetEl) targetEl.value = "";
        if (relationEl) relationEl.value = "";
        await loadCardLinks(currentCard);
        await loadBoard(currentProjectId);
      } catch (e) {
        showLinkError("Failed to add link: " + e.message);
      }
    });
  }

  // Attachment uploads: form picker, drag & drop onto the section, and
  // pasting an image into the comment box all attach images to the card.
  const attachmentForm = $("drawer-attachment-form");
  if (attachmentForm) {
    attachmentForm.addEventListener("submit", async (event) => {
      event.preventDefault();
      if (!currentCard) return;
      const fileEl = $("drawer-attachment-file");
      const files = fileEl && fileEl.files ? Array.from(fileEl.files) : [];
      if (fileEl) fileEl.value = "";
      await uploadAttachmentFiles(currentCard, files);
    });
  }
  const attachmentsSection = $("drawer-attachments");
  if (attachmentsSection) {
    attachmentsSection.addEventListener("dragover", (event) => {
      event.preventDefault();
      attachmentsSection.classList.add("drag-over");
    });
    attachmentsSection.addEventListener("dragleave", () => {
      attachmentsSection.classList.remove("drag-over");
    });
    attachmentsSection.addEventListener("drop", async (event) => {
      event.preventDefault();
      attachmentsSection.classList.remove("drag-over");
      if (!currentCard) return;
      const files = event.dataTransfer && event.dataTransfer.files
        ? Array.from(event.dataTransfer.files)
        : [];
      await uploadAttachmentFiles(currentCard, files);
    });
  }
  const commentBodyForPaste = $("drawer-comment-body");
  if (commentBodyForPaste) {
    commentBodyForPaste.addEventListener("paste", async (event) => {
      if (!currentCard) return;
      const items = (event.clipboardData && event.clipboardData.items) || [];
      const imageFiles = Array.from(items)
        .filter((item) => item.type && item.type.startsWith("image/"))
        .map((item) => item.getAsFile())
        .filter(Boolean);
      if (imageFiles.length === 0) return;
      event.preventDefault();
      await uploadAttachmentFiles(currentCard, imageFiles);
    });
  }

  const viewSessionBtn = $("drawer-view-session-btn");
  if (viewSessionBtn) {
    viewSessionBtn.textContent = "Jump into session";
    viewSessionBtn.addEventListener("click", () => {
      if (!currentCard) return;
      // Close the modal first: while it is open #main-layout (which holds
      // #chat-frame) is inert, so the opened tab would be invisible and
      // unfocusable. Keep the card in a local because closeDrawer() clears
      // currentCard.
      const card = currentCard;
      closeDrawer();
      return openCardSessionChat(card);
    });
  }

  const reviewSessionBtn = $("drawer-review-session-btn");
  if (reviewSessionBtn) {
    reviewSessionBtn.addEventListener("click", () => {
      if (!currentCard) return;
      // Same ordering as "Jump into session": leave the inert drawer state
      // before switching to the reviewer session tab.
      const card = currentCard;
      closeDrawer();
      return openReviewerSessionChat(card).catch(() => {});
    });
  }

  const sessionInfoBtn = $("session-viewer-info-btn");
  if (sessionInfoBtn) {
    sessionInfoBtn.addEventListener("click", async () => {
      await loadSessionInfo();
    });
  }

  const sessionRefreshBtn = $("session-viewer-refresh-btn");
  if (sessionRefreshBtn) {
    sessionRefreshBtn.addEventListener("click", async () => {
      // Standalone subagent view: reload by bare session id (reflects
      // completion) without touching coordinator-chat state.
      if (viewedSessionId && !viewedSessionCardId) {
        await openSessionById(viewedSessionId);
        return;
      }
      const id = activeSessionChatCardId() || lastSessionCardId || (currentCard && currentCard.id);
      if (!id) return;
      await loadSessionMessages(id);
      const bodyEl = $("session-viewer-body");
      if (bodyEl) bodyEl.scrollTop = bodyEl.scrollHeight;
    });
  }

  const sessionCreateTaskBtn = $("session-viewer-create-task-btn");
  if (sessionCreateTaskBtn) {
    sessionCreateTaskBtn.textContent = "Create task from this session";
    sessionCreateTaskBtn.addEventListener("click", () => {
      // While generating, clicking the "Generating..." button cancels it.
      if (createTaskAbortController) {
        cancelCreateTaskFromSession();
        return;
      }
      createTaskFromSession();
    });
  }

  const sessionCloseBtn = $("session-viewer-close-btn");
  if (sessionCloseBtn) {
    sessionCloseBtn.addEventListener("click", () => {
      cancelCreateTaskFromSession();
      closeSessionViewer();
    });
  }

  document.addEventListener("keydown", handleCardDrawerKeydown);
  document.addEventListener("keydown", handleProjectSettingsModalKeydown);

  const sessionJumpBtn = $("session-viewer-jump-latest");
  if (sessionJumpBtn) {
    sessionJumpBtn.addEventListener("click", () => {
      const el = $("session-viewer-body");
      chatShellScrollToBottom(el);
      setChatJumpLatestVisible("session-viewer-jump-latest", false);
    });
  }
  const sessionBodyEl = $("session-viewer-body");
  if (sessionBodyEl) {
    sessionBodyEl.addEventListener("scroll", () => {
      if (chatShellNearBottom(sessionBodyEl)) {
        setChatJumpLatestVisible("session-viewer-jump-latest", false);
      }
    });
    // Subtask/task child-session links (delegated: transcript nodes
    // are patched/replaced by polls, so per-node listeners would die).
    sessionBodyEl.addEventListener("click", (event) => {
      const target = event.target;
      const btn = target && typeof target.closest === "function"
        ? target.closest("[data-child-session-id]")
        : null;
      if (btn) {
        event.preventDefault();
        openChildSession(btn.dataset.childSessionId || btn.getAttribute("data-child-session-id"));
      }
    });
    bindTranscriptKeyboard(sessionBodyEl, "session-viewer-jump-latest");
  }

  const sessionBackBtn = $("session-viewer-back-btn");
  if (sessionBackBtn) {
    sessionBackBtn.addEventListener("click", () => {
      backToParentSession();
    });
  }

  const sessionChatForm = $("session-chat-form");
  if (sessionChatForm) {
    sessionChatForm.addEventListener("submit", async (event) => {
      event.preventDefault();
      await sendSessionChat();
    });
  }
  const sessionChatInput = $("session-chat-input");
  if (sessionChatInput) {
    bindChatComposerKeys(sessionChatInput, () => { sendSessionChat(); }, (e) => handleChatComposerMenuKeydown("session", e), "session");
    sessionChatInput.addEventListener("keydown", (e) => { handleChatShellModeEscape("session", e); });
    const sessionChatHint = $("session-chat-hint");
    if (sessionChatHint) sessionChatHint.textContent = "Enter to send · Shift+Enter for a new line · Shift+Tab cycle agent · Ctrl+P command palette";
    sessionChatInput.addEventListener("input", saveSessionDraft);
    sessionChatInput.addEventListener("input", () => { updateChatComposerMenu("session"); });
    sessionChatInput.addEventListener("blur", () => hideChatComposerMenu("session"));
    sessionChatInput.addEventListener("paste", async (event) => {
      const items = (event.clipboardData && event.clipboardData.items) || [];
      const pastedFiles = Array.from(items)
        .filter((item) => item.kind === "file")
        .map((item) => item.getAsFile())
        .filter(Boolean);
      if (pastedFiles.length === 0) return;
      event.preventDefault();
      await handleSessionAttachmentSelection(pastedFiles);
    });
    if (sessionChatForm) bindChatComposerDrop(sessionChatForm, handleSessionAttachmentSelection);
    renderSessionChatQueue();
    updateSessionComposerState();
    applyChatShellModeUi("session");
  }
  const sessionChatAttachInput = $("session-chat-attach-input") || $("session-attach-input");
  if (sessionChatAttachInput) {
    sessionChatAttachInput.addEventListener("change", async (event) => {
      await handleSessionAttachmentSelection(event.target.files);
      event.target.value = "";
    });
  }
  const sessionChatStopBtn = $("session-chat-stop-btn");
  if (sessionChatStopBtn) {
    sessionChatStopBtn.addEventListener("click", async () => {
      const stopCard = activeSessionChatCard() || currentCard;
      if (!stopCard || !stopCard.id) return;
      const stopCardId = stopCard.id;
      try {
        await fetchJson(
          `/api/cards/${stopCardId}/session-interrupt`,
          jsonOptions("POST", {})
        );
        setMessage("Session stopped.");
        sessionChatRunning = false;
        updateSessionComposerState();
        await loadSessionMessages(stopCardId).catch(() => {});
      } catch (e) {
        setMessage("Failed to stop session: " + e.message);
      }
    });
  }

  $("drawer-view-diff-btn").addEventListener("click", async () => {
    if (!currentCard) return;
    try {
      const data = await fetchJson(`/api/cards/${currentCard.id}/session-diff`);
      renderIntoPre("session-diff", data);
    } catch (e) {
      setMessage("Failed to load session diff: " + e.message);
    }
  });
}

mountChatShells();
setupOpenInOpenCodeMenus();
wireEvents();
boot();

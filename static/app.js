"use strict";
// opencode-board frontend: vanilla JS, no external dependencies (offline-friendly).

let currentUser = null;
let currentProjectId = null;
let currentBoard = null;
let currentCard = null;
let currentCardKind = null;
let allProviders = [];
let allModels = [];
let draggedCardId = null;
let lastSessionCardId = null;
let lastSessionSessionId = null;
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
let coordinatorChatReloadTimer = null;
let coordinatorChatQueue = [];
let pendingChatAttachments = [];
let coordinatorChatBuiltins = [];
let coordinatorChatOpencodeAgents = [];
let nearBottom = true;
let sessionUpdateReloadTimer = null;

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
let allProjectsBoard = null;
let projectNameById = {};
let agentsByProjectId = {};
// Agent-clone mode for the create-agent form: while set, submitting the
// form clones this existing agent (with the edited form values as
// overrides) instead of creating a brand-new agent from scratch.
let cloningAgentId = null;
let cloningAgentSlug = null;
let boardFilterText = "";
let boardFilterLabels = new Set();
let boardFilterAgentId = "";
let pendingFilterClearBeforeDrag = null;
let filterText = ""; // mirror of boardFilterText, kept in sync by setBoardFilterText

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
    }
  }, 250);
}

function handleSessionUpdate(data) {
  if (!data || data.type !== "session_update") return;
  const viewer = $("session-viewer");
  if (!viewer || viewer.hidden) return;
  const sid = String(data.session_id || data.sessionID || data.sessionId || "");
  if (!sid) return;
  const currentSessionId = currentCard ? String(currentCard.session_id || "") : "";
  const viewerSessionEl = $("session-viewer-session-id");
  const viewerSessionId =
    viewerSessionEl ? String(viewerSessionEl.textContent || "").trim() : "";
  const matchesCurrent = !!currentSessionId && currentSessionId === sid;
  const matchesLast =
    !!lastSessionCardId && !!viewerSessionId && viewerSessionId === sid;
  if (!matchesCurrent && !matchesLast) return;
  const targetCardId =
    currentCard && currentCard.id ? currentCard.id : lastSessionCardId;
  if (!targetCardId) return;
  if (sessionUpdateReloadTimer) clearTimeout(sessionUpdateReloadTimer);
  sessionUpdateReloadTimer = setTimeout(async () => {
    sessionUpdateReloadTimer = null;
    await loadSessionMessages(targetCardId).catch(() => {});
  }, 300);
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
  await loadProjects();
  await loadCoordinatorStatus();
  await loadDefaultModel();
  await loadOpencodeHealth();
  await loadPermissions();
  await loadQuestions();
  if (me && me.is_admin) {
    await loadUsers();
  }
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

async function loadProjects() {
  let data;
  try {
    data = await fetchJson("/api/projects");
  } catch (e) {
    setMessage("Failed to load projects: " + e.message);
    return;
  }
  const projects = asArray(data, ["projects"]);
  allProjects = projects;
  projectNameById = {};
  for (const project of projects) {
    if (project && project.id) {
      projectNameById[String(project.id)] = project.name || project.directory || String(project.id);
    }
  }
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

async function selectProject(projectId) {
  isAllProjectsView = false;
  boardViewMode = "project";
  const notice = $("all-projects-notice");
  if (notice) notice.hidden = true;
  const allBtn = $("all-projects-btn");
  if (allBtn) allBtn.classList.remove("active");
  currentProjectId = projectId;
  // Refresh active highlight.
  const raw = await fetchJson("/api/projects").catch(() => null);
  const projects = asArray(raw, ["projects"]);
  if (projects.length) {
    allProjects = projects;
    projectNameById = {};
    for (const project of projects) {
      if (project && project.id) {
        projectNameById[String(project.id)] =
          project.name || project.directory || String(project.id);
      }
    }
  }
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
  await loadBoard(projectId);
  await loadAgents(projectId);
  await loadProvidersAndModels(projectId);
  await loadCoordinatorChat(projectId);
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
  body.innerHTML = chatMessageHtml(message.body || "");
  el.appendChild(body);
  const chatFiles = Array.isArray(message.files)
    ? message.files
    : (Array.isArray(message.attachments) ? message.attachments : []);
  if (chatFiles.length > 0) {
    const filesEl = document.createElement("div");
    filesEl.className = "sv-user-files";
    filesEl.innerHTML = chatFiles
      .map((file) => sessionAttachmentHtml(file, null))
      .join("");
    el.appendChild(filesEl);
  }
  if (message.role === "user") {
    const retryBtn = document.createElement("button");
    retryBtn.type = "button";
    retryBtn.className = "coordinator-chat-retry-btn";
    retryBtn.textContent = "Retry";
    retryBtn.addEventListener("click", () => {
      resendChatMessage(message.body || "");
    });
    el.appendChild(retryBtn);
  }
  const actions = Array.isArray(message.actions) ? message.actions : [];
  if (actions.length) {
    const chips = document.createElement("div");
    chips.className = "coordinator-chat-actions";
    for (const action of actions) {
      const chip = document.createElement("span");
      chip.className =
        "badge coordinator-chat-action-chip coordinator-chat-action-" + (action.status || "");
      chip.textContent = (action.op || "unknown") + ": " + (action.status || "");
      if (action.error) chip.title = action.error;
      chips.appendChild(chip);
    }
    el.appendChild(chips);
  }
  return el;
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

function showCoordinatorChatTyping(text) {
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return null;
  const stickToBottom = updateChatNearBottom(listEl);
  let el = listEl.querySelector(".coordinator-chat-typing");
  if (!el) {
    el = document.createElement("div");
    el.className =
      "coordinator-chat-message coordinator-chat-message-coordinator coordinator-chat-typing";
    listEl.appendChild(el);
  }
  el.textContent = text || "Coordinator is thinking…";
  if (stickToBottom) listEl.scrollTop = listEl.scrollHeight;
  return el;
}

function appendOptimisticChatMessage(messageText) {
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return null;
  const stickToBottom = updateChatNearBottom(listEl);
  if (!listEl.querySelector(".coordinator-chat-message")) listEl.innerHTML = "";
  const el = renderCoordinatorChatMessage({
    role: "user",
    author_name: currentUser ? currentUser.name : "",
    body: messageText,
  });
  el.classList.add("coordinator-chat-optimistic");
  listEl.appendChild(el);
  fadeInNewChatMessages(listEl, ".coordinator-chat-message");
  const typing = showCoordinatorChatTyping("Coordinator is thinking…");
  if (stickToBottom) listEl.scrollTop = listEl.scrollHeight;
  return typing;
}

function clearCoordinatorChatProvisional() {
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return;
  listEl
    .querySelectorAll(".coordinator-chat-typing, .coordinator-chat-optimistic")
    .forEach((el) => el.remove());
}

function setCoordinatorChatInterruptVisible(visible) {
  const btn = $("coordinator-chat-interrupt-btn");
  if (btn) btn.hidden = !visible;
}

function queueChatMessage(message, files) {
  coordinatorChatQueue.push({ message, files: files || [] });
}

async function sendCoordinatorChatMessage(message, files) {
  coordinatorChatSendInFlight = true;
  setCoordinatorChatInterruptVisible(true);
  appendOptimisticChatMessage(message);
  try {
    const payload = { message };
    if (files && files.length) payload.files = files;
    await fetchJson(
      `/api/projects/${currentProjectId}/coordinator-chat`,
      jsonOptions("POST", payload)
    );
    // Both messages are persisted server-side now; drop the
    // optimistic/provisional nodes and reload history to reconcile
    // without duplicates.
    clearCoordinatorChatProvisional();
    await loadCoordinatorChat(currentProjectId).catch(() => {});
    await loadBoard(currentProjectId);
    await loadCoordinatorStatus();
  } catch (e) {
    clearCoordinatorChatProvisional();
    setMessage("Coordinator Chat failed: " + e.message);
    await loadCoordinatorChat(currentProjectId).catch(() => {});
  } finally {
    coordinatorChatSendInFlight = false;
    setCoordinatorChatInterruptVisible(false);
  }
  // Flush the next queued message regardless of this send's outcome.
  if (coordinatorChatQueue.length > 0) {
    const next = coordinatorChatQueue.shift();
    await sendCoordinatorChatMessage(next.message, next.files);
  }
}

async function resendChatMessage(text) {
  const message = String(text || "").trim();
  if (!message || !currentProjectId || isAllProjectsView) return;
  if (coordinatorChatSendInFlight) {
    queueChatMessage(message, []);
    return;
  }
  await sendCoordinatorChatMessage(message, []);
}

function renderChatAttachmentChips() {
  const container = $("chat-attach-chips");
  if (!container) return;
  container.innerHTML = "";
  pendingChatAttachments.forEach((attachment, index) => {
    const chip = document.createElement("span");
    chip.className = "badge chat-attach-chip";
    chip.textContent = attachment.name || "attachment";
    const removeBtn = document.createElement("button");
    removeBtn.type = "button";
    removeBtn.textContent = "×";
    removeBtn.addEventListener("click", () => {
      pendingChatAttachments.splice(index, 1);
      renderChatAttachmentChips();
    });
    chip.appendChild(document.createTextNode(" "));
    chip.appendChild(removeBtn);
    container.appendChild(chip);
  });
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
}

function handleCoordinatorChatPartial(data) {
  if (!coordinatorChatMatchesCurrentProject(data)) return;
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return;
  showCoordinatorChatTyping(data.text || "");
}

function handleCoordinatorChatMessageEvent(data) {
  if (!coordinatorChatMatchesCurrentProject(data)) return;
  if (coordinatorChatReloadTimer) clearTimeout(coordinatorChatReloadTimer);
  coordinatorChatReloadTimer = setTimeout(async () => {
    coordinatorChatReloadTimer = null;
    // While our own send is in flight the POST completion handler
    // reconciles the list; reloading here would clobber the
    // provisional typing bubble.
    if (coordinatorChatSendInFlight) return;
    await loadCoordinatorChat(currentProjectId).catch(() => {});
  }, 250);
}

async function loadCoordinatorChat(projectId) {
  const pid = projectId || currentProjectId;
  if (!pid) return;
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return;
  let chatSessionId = "";
  try {
    const data = await fetchJson(`/api/projects/${pid}/coordinator-chat/messages`);
    chatSessionId = (data && data.session_id) || "";
    const messages = asArray(data, ["messages"]);
    listEl.innerHTML = "";
    if (messages.length === 0) {
      listEl.innerHTML = "<p>No messages yet.</p>";
    } else {
      for (const message of messages) {
        listEl.appendChild(renderCoordinatorChatMessage(message));
      }
    }
    fadeInNewChatMessages(listEl, ".coordinator-chat-message");
    if (nearBottom) listEl.scrollTop = listEl.scrollHeight;
  } catch (e) {
    setMessage("Failed to load Coordinator Chat: " + e.message);
  }
  // Full coordinator session transcript (tool calls / reasoning),
  // rendered through the same view as "Jump into session". Any
  // failure (e.g. no coordinator session yet) leaves it empty. This
  // runs on every refresh, including after a chat POST completes.
  const transcriptEl = $("coordinator-chat-transcript");
  if (transcriptEl) {
    try {
      const transcript = await fetchJson(`/api/projects/${pid}/coordinator-chat/transcript`);
      const transcriptMessages = Array.isArray(transcript)
        ? transcript
        : asArray(transcript, ["messages", "data"]);
      let permissions = [];
      let questions = [];
      if (chatSessionId) {
        const [permissionResult, questionResult] = await Promise.allSettled([
          fetchJson("/api/opencode/permissions"),
          fetchJson("/api/opencode/questions"),
        ]);
        if (permissionResult.status === "fulfilled") {
          const permissionData = permissionResult.value;
          const all = Array.isArray(permissionData)
            ? permissionData
            : asArray(permissionData, ["permissions", "data"]);
          permissions = all.filter((perm) => {
            const sid = perm && (perm.sessionID || perm.sessionId || perm.session_id);
            return String(sid || "") === String(chatSessionId);
          });
        }
        if (questionResult.status === "fulfilled") {
          const questionData = questionResult.value;
          const all = Array.isArray(questionData)
            ? questionData
            : asArray(questionData, ["questions", "forms"]);
          questions = all.filter(
            (question) => sessionQuestionSessionId(question) === String(chatSessionId)
          );
        }
      }
      renderSessionTranscript(transcriptMessages, transcriptEl, {
        session_id: chatSessionId,
      }, {
        permissions: permissions,
        questions: questions,
      });
      updateCoordinatorWaitingState(permissions, questions);
    } catch (e) {
      transcriptEl.innerHTML = "";
      updateCoordinatorWaitingState([], []);
    }
  }
  await loadCoordinatorChatSettings(pid);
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
  const addOption = (value, label) => {
    const v = String(value || "").trim();
    if (!v || seen.has(v)) return;
    seen.add(v);
    const opt = document.createElement("option");
    opt.value = v;
    opt.textContent = label || v;
    select.appendChild(opt);
  };
  const defaultOpt = document.createElement("option");
  defaultOpt.value = "";
  defaultOpt.textContent = "(default: build)";
  seen.add("");
  select.appendChild(defaultOpt);
  const profiles = (currentProjectId && agentsByProjectId[String(currentProjectId)]) || [];
  for (const agent of profiles) addOption(agent.slug || agent.id, agent.slug || agent.id);
  for (const builtin of coordinatorChatBuiltins || []) {
    addOption(builtin.slug || builtin.id || builtin.name, builtin.name || builtin.slug || builtin.id);
  }
  for (const entry of coordinatorChatOpencodeAgents || []) {
    addOption(entry.slug || entry.id, entry.name || entry.slug || entry.id);
  }
  if (previous && !seen.has(previous)) addOption(previous, previous);
  select.value = previous;
}

async function loadCoordinatorChatSettings(projectId) {
  const pid = projectId || currentProjectId;
  if (!pid) return;
  try {
    const settings = await fetchJson(`/api/projects/${pid}/coordinator-chat/settings`);
    await loadProvidersAndModels(pid);
    populateChatProviderSelect(settings.provider_id || "");
    populateChatModelSelect(settings.provider_id || "", settings.model_id || "");
    populateChatAgentSelect(settings.agent_slug || "");
    const variantEl = $("chat-variant-input");
    if (variantEl) variantEl.value = settings.variant || "";
  } catch (e) {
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
  // Refresh the project lookup so per-card project badges resolve.
  try {
    const data = await fetchJson("/api/projects");
    const projects = asArray(data, ["projects"]);
    if (projects.length) {
      allProjects = projects;
      projectNameById = {};
      for (const project of projects) {
        if (project && project.id) {
          projectNameById[String(project.id)] =
            project.name || project.directory || String(project.id);
        }
      }
    }
  } catch (e) { /* fall through: badges degrade to project_id */ }

  let aggregated = null;
  try {
    // Preferred: the server-side aggregated board (GET /api/board). Its
    // cards already carry project_id and project_name.
    const data = await fetchJson("/api/board");
    if (data && Array.isArray(data.lists)) {
      aggregated = data;
      if (Array.isArray(data.projects)) {
        for (const project of data.projects) {
          if (project && project.id) {
            projectNameById[String(project.id)] =
              project.name || project.directory || String(project.id);
          }
        }
      }
    }
  } catch (e) {
    aggregated = null; // fall back to client-side aggregation below
  }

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
    currentBoard = mergeBoardsByKind(boards.filter(Boolean));
  }
  allProjectsBoard = currentBoard;
  renderBoard(currentBoard);
  renderBoardNowStrip(currentBoard);
  refreshBoardFilterControls();
  return currentBoard;
}

async function selectAllProjects() {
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

async function loadBoard(projectId) {
  // In the All-projects view every reload (WS events, drawer saves, quick
  // adds, ticks) must refresh the aggregated board, not one project.
  if (isAllProjectsView || projectId === ALL_PROJECTS_ID || projectId === "all") {
    return loadAllProjectsBoard();
  }
  const pid = projectId || currentProjectId;
  if (!pid) {
    renderBoardNowStrip(null);
    return;
  }
  let boardData;
  try {
    boardData = await fetchJson(`/api/projects/${pid}/board`);
  } catch (e) {
    setMessage("Failed to load board: " + e.message);
    return;
  }
  currentBoard = boardData;
  renderBoard(boardData);
  renderBoardNowStrip(boardData);
  refreshBoardFilterControls();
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

function renderBoard(data) {
  const columnsEl = $("board-columns");
  columnsEl.innerHTML = "";
  const lists = boardLists(data);
  const filtersActive = hasActiveBoardFilters();
  let totalCount = 0;
  let visibleCount = 0;
  for (const [listIndex, list] of lists.entries()) {
    const column = document.createElement("section");
    column.className = "column";
    column.dataset.listId = list.id;
    column.dataset.kind = list.kind || "";
    column.setAttribute("data-list-id", list.id);
    column.setAttribute("data-kind", list.kind || "");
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
    // Client-side filtering: only matching cards are rendered, but the
    // underlying board data (and its ordering) is left untouched.
    const cards = filtersActive ? filterBoardCards(allCards) : allCards;
    visibleCount += cards.length;

    const heading = document.createElement("h3");
    const nameSpan = document.createElement("span");
    nameSpan.className = "column-name";
    nameSpan.textContent = list.name || list.kind || "List";
    const kindBadge = document.createElement("span");
    kindBadge.className = "badge kind";
    kindBadge.textContent = list.kind || "";
    const countBadge = document.createElement("span");
    countBadge.className = "badge column-count";
    countBadge.textContent = String(allCards.length);
    countBadge.title = allCards.length + (allCards.length === 1 ? " card" : " cards");
    heading.append(nameSpan, kindBadge, countBadge);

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
      try {
        await fetchJson(`/api/cards/${cardId}`, jsonOptions("PATCH", { list_id: list.id }));
        await loadBoard(currentProjectId);
      } catch (e) {
        setMessage("Failed to move card: " + e.message);
      }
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
}

function renderBoardNowStrip(board) {
  const strip = $("board-now-strip");
  if (!strip) return;
  if (!board) {
    strip.innerHTML = "";
    strip.hidden = true;
    return;
  }
  const lists = boardLists(board);
  const allCards = [];
  for (const list of lists) {
    const cards = Array.isArray(list.cards) ? list.cards : asArray(list, ["cards"]);
    for (const card of cards) allCards.push(card);
  }
  const groups = [
    { kind: "ready", label: "Ready" },
    { kind: "in_progress", label: "In Progress" },
    { kind: "review", label: "Review" },
  ];
  let html = "";
  for (const group of groups) {
    const groupCards = [];
    for (const list of lists) {
      if ((list.kind || "") !== group.kind) continue;
      const cards = Array.isArray(list.cards) ? list.cards : asArray(list, ["cards"]);
      for (const card of cards) groupCards.push(card);
    }
    html += '<section class="board-now-strip-group" data-kind="' + escapeHtml(group.kind) + '">';
    html += '<h3 class="board-now-strip-group-title">' + escapeHtml(group.label) +
      ' <span class="badge board-now-strip-count">' + escapeHtml(String(groupCards.length)) + "</span></h3>";
    if (groupCards.length === 0) {
      html += '<span class="board-now-strip-empty now-strip-empty muted">none</span>';
    } else {
      for (const card of groupCards) {
        const title = String(card.title || "(untitled)").trim() || "(untitled)";
        const slug = card.agent_slug || card.pinned_agent_slug || card.pinned_slug || "";
        const hasAgent = !!(slug || card.agent_id || card.pinned_agent_id ||
          card.agent_provider_id || card.agent_model_id || card.model_id || card.pinned_model_id);
        let agentLabel;
        if (!hasAgent) {
          agentLabel = "unassigned";
        } else {
          const displaySlug = slug ||
            (card.pinned_agent_id ? "pinned agent" : card.agent_id || "agent");
          agentLabel = displaySlug + " · " + cardModelLabel(card);
        }
        if (group.kind === "ready" && card.session_id) {
          agentLabel += " · starting…";
        }
        html += '<button type="button" class="now-chip" data-card-id="' + escapeHtml(card.id) + '">' +
          '<span class="now-chip-title">' + escapeHtml(title) + "</span>" +
          '<span class="now-chip-agent">' + escapeHtml(agentLabel) + "</span>" +
          "</button>";
      }
    }
    html += "</section>";
  }
  strip.innerHTML = html;
  strip.hidden = false;
  for (const chip of strip.querySelectorAll(".now-chip")) {
    chip.addEventListener("click", () => {
      const cardId = chip.getAttribute("data-card-id");
      const card = allCards.find((c) => String(c.id) === String(cardId));
      if (card) openDrawer(card);
    });
  }
}

function landingShortCommit(card) {
  return ((card && card.landing_commit) || "").slice(0, 7);
}

function landingDrawerText(card) {
  const status = card && card.landing_status;
  const branch = (card && card.landing_branch) || "ticket branch";
  if (status === "landing") {
    return "Landing in progress — merging " + branch + " and running tests…";
  }
  if (status === "failed") {
    return "Landing failed — see comments below.";
  }
  if (status === "landed") {
    const short = landingShortCommit(card);
    if (short) {
      return "Landed " + branch + " as " + short;
    }
    if (card.landing_branch) {
      return "Landed " + card.landing_branch;
    }
    return "Landed";
  }
  return "";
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
      approveBtn.textContent = "Landing…";
    } else {
      approveBtn.disabled = false;
      approveBtn.textContent = "Approve";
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
        setMessage("Landed " + landingShortCommit(updated) + " — card moved to Done");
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
        setMessage("Landing failed — see comments below.");
      }
    } finally {
      inFlight = false;
    }
  }, 2000);
}

function renderCard(card, options) {
  const opts = options || {};
  const showProject = opts.showProject || isAllProjectsView || !!card.project_name;
  const el = document.createElement("article");
  const sourceSessionId = card.source_session_id || card.sourceSessionId || "";
  // Animated border while the card's session is running: the server flags
  // `session_running` (session assigned + card in the In Progress list);
  // the list_kind/kind check is a fallback for payloads without the flag.
  const sessionRunning =
    card.session_running === true ||
    (!!card.session_id &&
      (card.list_kind === "in_progress" || card.kind === "in_progress"));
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
      text = "Landing…";
    } else if (card.landing_status === "failed") {
      variant = " landing-badge-failed";
      text = "Landing failed";
    } else if (card.landing_status === "landed") {
      variant = " landing-badge-ok ok";
      const short = landingShortCommit(card);
      text = short ? "Landed " + short : "Landed";
    }
    badge.className = "badge landing-badge" + variant;
    badge.textContent = text;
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

  if (card.description) {
    const desc = document.createElement("p");
    desc.textContent = card.description;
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

async function loadAgentsForDrawer(card) {
  const select = $("drawer-pinned-agent");
  select.innerHTML = "";
  const empty = document.createElement("option");
  empty.value = "";
  empty.textContent = "(no pinned agent)";
  select.appendChild(empty);
  let agents = [];
  // In the All-projects view the card may belong to another project than
  // the currently selected one; its pinned-agent list comes from its own
  // project (cards carry project_id).
  const drawerProjectId = (card && card.project_id) || currentProjectId;
  if (!drawerProjectId) return agents;
  try {
    const data = await fetchJson(`/api/projects/${drawerProjectId}/agents`);
    agents = asArray(data, ["agents"]);
    for (const agent of agents) {
      const opt = document.createElement("option");
      opt.value = agent.id;
      const slug = agent.slug || agent.name || agent.id;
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
  const viewSessionBtnEl = $("drawer-view-session-btn");
  if (viewSessionBtnEl) viewSessionBtnEl.hidden = false;
  const viewDiffBtnEl = $("drawer-view-diff-btn");
  if (viewDiffBtnEl) viewDiffBtnEl.hidden = false;
  $("drawer-title").value = card.title || "";
  $("drawer-description").value = card.description || "";
  setDescriptionEditorMode("write");
  renderDescriptionPreview();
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

  // Conditional action buttons based on the card's list kind.
  $("drawer-approve-btn").hidden = currentCardKind !== "review";
  $("drawer-request-changes-btn").hidden = currentCardKind !== "review";
  $("drawer-retry-btn").hidden = currentCardKind !== "blocked";
  $("drawer-interrupt-btn").hidden = currentCardKind !== "in_progress";

  stopSessionViewerAutoRefresh();
  lastSessionCardId = null;
  closeSessionViewer();
  const sessionMessagesEl = $("session-messages");
  if (sessionMessagesEl) sessionMessagesEl.textContent = "";
  const sessionPermissionsEl = $("session-permissions");
  if (sessionPermissionsEl) sessionPermissionsEl.innerHTML = "";
  $("session-diff").textContent = "";
  $("drawer-output").textContent = "";
  $("card-drawer").hidden = false;
  updateDrawerLandingRow(card);
  if (card.landing_status === "landing") {
    pollLanding(card.id);
  }
  await loadComments(card);
  await loadAttachments(card);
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
    body.className = "drawer-comment-body";
    body.textContent = comment.body || "";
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

function closeDrawer() {
  stopLandingPoll();
  const landingRow = $("drawer-landing-row");
  if (landingRow) landingRow.hidden = true;
  const landingText = $("drawer-landing-text");
  if (landingText) landingText.textContent = "";
  // Closing the drawer cancels any in-flight "create task from session"
  // generation so a late result can never reopen the form unexpectedly.
  cancelCreateTaskFromSession();
  pendingCreateFromSession = null;
  stopSessionViewerAutoRefresh();
  closeSessionViewer();
  $("card-drawer").hidden = true;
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

function sessionTextOf(msg) {
  if (!msg) return "";
  if (typeof msg === "string") return msg;
  if (typeof msg.text === "string" && msg.text) return msg.text;
  if (Array.isArray(msg.content)) {
    const parts = [];
    for (const part of msg.content) {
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

function markdownLiteSafeUrl(raw) {
  const url = String(raw == null ? "" : raw).trim();
  if (!url) return "";
  // Only allow explicit web/mail/relative links. `javascript:` and `data:`
  // URLs are rejected so agent- or user-authored Markdown cannot inject
  // script through a link target.
  if (/^(https?:\/\/|mailto:|\/|#)/i.test(url)) return url;
  return "";
}

function markdownLite(text, options) {
  const opts = options || {};
  // Always escape HTML first; every transform below works on the escaped
  // text, so user-authored markup can never become live HTML.
  let html = escapeHtml(text == null ? "" : text);
  // Fenced blocks keep their language hint for code-block styling; the
  // language is sanitised because it becomes an attribute.
  const codeBlocks = [];
  html = html.replace(/```([^\n]*)\n?([\s\S]*?)```/g, (match, info, code) => {
    const lang = String(info || "")
      .trim()
      .split(/\s+/)[0]
      .replace(/[^a-zA-Z0-9_+-]/g, "");
    codeBlocks.push({ code: code, lang: lang });
    return "\u0000" + (codeBlocks.length - 1) + "\u0000";
  });
  // Inline code is parked before link detection so a URL inside `code` is
  // never turned into a link.
  const inlineCodes = [];
  html = html.replace(/`([^`\n]+)`/g, (match, code) => {
    inlineCodes.push(code);
    return "\u0001" + (inlineCodes.length - 1) + "\u0001";
  });
  html = html.replace(/^#{1,6}\s+([^\n]+)$/gm, "<h4>$1</h4>");
  // Task-list items before generic bullets. In the description preview
  // (opts.interactiveChecklist) these are clickable checkboxes carrying
  // data-checklist-index; elsewhere (session viewer) they render disabled.
  let checklistIndex = 0;
  html = html.replace(
    /^([ \t]*)(?:[-*+])[ \t]+\[([ xX])\][ \t]?([^\n]*)$/gm,
    (match, indent, mark, itemText) => {
      const idx = checklistIndex;
      checklistIndex += 1;
      const checked = mark === "x" || mark === "X";
      return (
        '<div class="task-list-item checklist-item' +
        (checked ? " is-done done" : "") +
        '" data-checklist-index="' + idx + '" data-checked="' + checked + '">' +
        '<input type="checkbox" class="checklist-checkbox task-list-checkbox"' +
        ' data-checklist-index="' + idx + '"' +
        (checked ? " checked" : "") +
        (opts.interactiveChecklist ? "" : " disabled") +
        "> " +
        '<span class="task-list-text">' + (itemText || "") + "</span></div>"
      );
    }
  );
  html = html.replace(/^\s*[-*]\s+([^\n]+)$/gm, "• $1");
  html = html.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  // Markdown links first, parked as placeholders, then bare autolinks on
  // the remaining text. Both use safe targets and open in a new tab.
  const links = [];
  html = html.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (match, label, url) => {
    const safe = markdownLiteSafeUrl(url);
    if (!safe) return match;
    links.push(
      '<a class="sv-link" href="' + safe + '" target="_blank" rel="noreferrer noopener">' + label + "</a>"
    );
    return "\u0002" + (links.length - 1) + "\u0002";
  });
  html = html.replace(/(^|[\s(])(https?:\/\/[^\s<]+)/g, (match, prefix, url) => {
    let trailing = "";
    let clean = url;
    const punctuation = /[.,;:!?]+$/.exec(clean);
    if (punctuation) {
      trailing = punctuation[0];
      clean = clean.slice(0, -trailing.length);
    }
    if (!clean) return match;
    return (
      prefix +
      '<a class="sv-link" href="' + clean + '" target="_blank" rel="noreferrer noopener">' +
      clean +
      "</a>" +
      trailing
    );
  });
  html = html.replace(/\u0001(\d+)\u0001/g, (match, idx) => "<code>" + inlineCodes[Number(idx)] + "</code>");
  html = html.replace(/\u0002(\d+)\u0002/g, (match, idx) => links[Number(idx)]);
  html = html.replace(/\u0000(\d+)\u0000/g, (match, idx) => {
    const block = codeBlocks[Number(idx)];
    return (
      '<pre class="sv-code"' +
      (block.lang ? ' data-lang="' + block.lang + '"' : "") +
      "><code>" + block.code + "</code></pre>"
    );
  });
  return html;
}

// ---------------------------------------------------------------------------
// Description editor: Write / Preview tabs + clickable checklist preview

let descriptionEditorMode = "write";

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

function sessionToolIcon(name) {
  const tool = String(name || "").toLowerCase();
  if (/^(read|view|open)$/.test(tool)) return "▤";
  if (/^(write|edit|patch|multiedit|apply_patch)$/.test(tool)) return "✎";
  if (/^(shell|bash|exec|command)$/.test(tool)) return "❯";
  if (/^(glob|grep|search|find)$/.test(tool)) return "⌕";
  if (/^(webfetch|fetch|http|websearch)$/.test(tool)) return "◈";
  if (/^(task|todo|todowrite|todoredo)$/.test(tool)) return "☑";
  if (/question/.test(tool)) return "?";
  if (/skill/.test(tool)) return "◆";
  return "•";
}

function sessionToolStatusInfo(statusLower) {
  switch (statusLower) {
    case "completed":
    case "done":
      return { label: "done", icon: "✓" };
    case "error":
      return { label: "error", icon: "✗" };
    case "running":
    case "streaming":
      return { label: "running", icon: "◐" };
    case "pending":
      return { label: "pending", icon: "…" };
    default:
      return { label: statusLower || "unknown", icon: "•" };
  }
}

function sessionToolTitle(part, state) {
  const metadata = (state.metadata && typeof state.metadata === "object") ? state.metadata : {};
  const input = (state.input !== undefined && state.input !== null)
    ? state.input
    : (part && part.input);
  const pick = (value) => String(value == null ? "" : value).trim().split("\n")[0].slice(0, 180);
  if (metadata.title) return pick(metadata.title);
  if (input && typeof input === "object") {
    for (const key of ["description", "command", "path", "filePath", "file_path", "pattern", "query", "url"]) {
      if (input[key]) return pick(input[key]);
    }
  }
  return part && part.title ? pick(part.title) : "";
}

function sessionToolInputHtml(input, open) {
  if (input === undefined || input === null) return "";
  const detailsOpen = open ? " open" : "";
  if (typeof input !== "object" || Array.isArray(input)) {
    const text = typeof input === "string" ? input : (() => {
      try { return JSON.stringify(input, null, 2); } catch (e) { return String(input); }
    })();
    return '<details class="sv-tool-section"' + detailsOpen +
      "><summary>Input</summary><pre class=\"sv-tool-code\">" +
      escapeHtml(text) + "</pre></details>";
  }
  const used = new Set();
  let body = "";
  const emitScalar = (key) => {
    const value = input[key];
    if (value === null || value === undefined || typeof value === "object") return;
    if (used.has(key)) return;
    used.add(key);
    const label = key
      .replace(/([a-z])([A-Z])/g, "$1 $2")
      .replaceAll("_", " ")
      .toLowerCase();
    if (key === "command") {
      body += '<pre class="sv-tool-code sv-tool-command">$ ' + escapeHtml(String(value)) + "</pre>";
    } else {
      body += '<div class="sv-tool-field"><span class="sv-tool-field-key">' +
        escapeHtml(label) + '</span><span class="sv-tool-field-value">' +
        escapeHtml(String(value)) + "</span></div>";
    }
  };
  for (const key of ["command", "path", "filePath", "file_path", "filename", "pattern", "query", "url", "description", "prompt"]) {
    emitScalar(key);
  }
  for (const key of Object.keys(input)) {
    if (input[key] !== null && typeof input[key] !== "object") emitScalar(key);
  }
  const rest = {};
  let hasRest = false;
  for (const key of Object.keys(input)) {
    if (!used.has(key) && input[key] !== null && typeof input[key] === "object") {
      rest[key] = input[key];
      hasRest = true;
    }
  }
  if (hasRest) {
    body += '<pre class="sv-tool-code">' +
      escapeHtml((() => { try { return JSON.stringify(rest, null, 2); } catch (e) { return String(rest); } })()) +
      "</pre>";
  }
  if (!body) {
    body = '<pre class="sv-tool-code">' +
      escapeHtml((() => { try { return JSON.stringify(input, null, 2); } catch (e) { return String(input); } })()) +
      "</pre>";
  }
  return '<details class="sv-tool-section"' + detailsOpen +
    "><summary>Input</summary>" + body + "</details>";
}

function sessionDiffStats(patch) {
  let additions = 0;
  let deletions = 0;
  for (const line of String(patch || "").split("\n")) {
    if (line.startsWith("+") && !line.startsWith("+++")) additions += 1;
    else if (line.startsWith("-") && !line.startsWith("---")) deletions += 1;
  }
  return { additions: additions, deletions: deletions };
}

function sessionDiffLines(patch) {
  return String(patch || "")
    .split("\n")
    .map((line) => {
      let cls = "sv-diff-line sv-diff-ctx";
      if (/^(?:\+\+\+|---|Index:|diff |\\ No newline)/.test(line)) {
        cls = "sv-diff-line sv-diff-meta";
      } else if (line.startsWith("@@")) {
        cls = "sv-diff-line sv-diff-hunk";
      } else if (line.startsWith("+")) {
        cls = "sv-diff-line sv-diff-add";
      } else if (line.startsWith("-")) {
        cls = "sv-diff-line sv-diff-del";
      }
      return '<span class="' + cls + '">' + escapeHtml(line) + "</span>";
    })
    .join("\n");
}

function sessionToolDiffHtml(state) {
  const metadata = (state && state.metadata && typeof state.metadata === "object") ? state.metadata : {};
  let files = Array.isArray(metadata.files) ? metadata.files : [];
  if (files.length === 0 && Array.isArray(metadata.diff)) files = metadata.diff;
  if (files.length === 0 && typeof metadata.diff === "string") {
    files = [{ file: metadata.file || metadata.path || "", patch: metadata.diff }];
  }
  if (files.length === 0 && typeof metadata.patch === "string") {
    files = [{ file: metadata.file || metadata.path || "", patch: metadata.patch }];
  }
  if (files.length === 0) return "";
  let html = "";
  for (const entry of files) {
    let file = "";
    let patch = "";
    let additions = null;
    let deletions = null;
    let status = "";
    if (typeof entry === "string") {
      patch = entry;
    } else if (entry && typeof entry === "object") {
      file = entry.file || entry.path || entry.filename || "";
      patch = entry.patch || entry.diff || "";
      additions = Number(entry.additions);
      deletions = Number(entry.deletions);
      status = entry.status || "";
    }
    if (!patch) continue;
    const stats = sessionDiffStats(patch);
    if (!Number.isFinite(additions)) additions = stats.additions;
    if (!Number.isFinite(deletions)) deletions = stats.deletions;
    html += '<div class="sv-diff">';
    html += '<div class="sv-diff-header"><span class="sv-diff-file">' +
      escapeHtml(file || "diff") + "</span>";
    if (status) {
      html += '<span class="sv-diff-status">' + escapeHtml(String(status)) + "</span>";
    }
    html += '<span class="sv-diff-stats"><span class="sv-diff-add-count">+' +
      escapeHtml(String(additions)) + '</span> <span class="sv-diff-del-count">-' +
      escapeHtml(String(deletions)) + "</span></span></div>";
    html += '<pre class="sv-diff-body">' + sessionDiffLines(patch) + "</pre>";
    html += "</div>";
  }
  return html;
}

function sessionToolHtml(part) {
  const state = (part && typeof part.state === "object" && part.state) || {};
  const status = String(state.status || part.status || "").trim();
  const statusLower = status.toLowerCase();
  const statusInfo = sessionToolStatusInfo(statusLower);
  const toolName = part.name || part.tool || "tool";
  const title = sessionToolTitle(part, state);
  const toolClass = "sv-tool" +
    (statusLower === "error" ? " sv-tool-error" : "") +
    (statusLower ? " sv-tool-" + statusLower.replace(/[^a-z0-9-]/g, "") : "");
  let html = '<div class="' + escapeHtml(toolClass) + '" data-status="' + escapeHtml(status) + '">';
  html += '<div class="sv-tool-header">';
  html += '<span class="sv-tool-icon" aria-hidden="true">' +
    escapeHtml(sessionToolIcon(toolName)) + "</span>";
  html += '<strong class="sv-tool-name">' + escapeHtml(toolName) + "</strong>";
  html += '<span class="sv-tool-status">' +
    escapeHtml(statusInfo.icon + " " + statusInfo.label) + "</span>";
  if (title) html += '<span class="sv-tool-title">' + escapeHtml(title) + "</span>";
  html += "</div>";
  html += '<div class="sv-tool-body">';
  const input = state.input !== undefined ? state.input : part.input;
  html += sessionToolInputHtml(input, statusLower === "running" || statusLower === "streaming");
  html += sessionToolDiffHtml(state);
  const outputText = sessionToolOutputText(state);
  if (outputText) {
    const capped = outputText.length > 20000
      ? outputText.slice(0, 20000) + "\n… output truncated"
      : outputText;
    html += '<details class="sv-tool-section"' + (statusLower === "error" ? " open" : "") +
      "><summary>Output</summary><pre class=\"sv-tool-code\">" +
      escapeHtml(capped) + "</pre></details>";
  }
  if (state.error) {
    const errorText = typeof state.error === "string"
      ? state.error
      : (() => { try { return JSON.stringify(state.error, null, 2); } catch (e) { return String(state.error); } })();
    html += '<pre class="sv-tool-code sv-tool-error-text">' + escapeHtml(errorText) + "</pre>";
  } else if (statusLower === "error" && outputText) {
    html += '<pre class="sv-tool-code sv-tool-error-text">' + escapeHtml(outputText) + "</pre>";
  }
  html += "</div></div>";
  return html;
}

function sessionFileMeta(file) {
  if (typeof file === "string") return { name: file, url: "", mime: "" };
  const obj = (file && typeof file === "object") ? file : {};
  const source = (obj.source && typeof obj.source === "object") ? obj.source : {};
  const name = obj.filename || obj.name || obj.path || obj.id || source.name || "attachment";
  const mime = obj.mime || obj.content_type || obj.contentType || source.mime || "";
  let url = typeof obj.url === "string" ? obj.url : "";
  const data = typeof obj.data === "string" ? obj.data : (typeof source.data === "string" ? source.data : "");
  if (!url && data) {
    url = "data:" + (mime || "application/octet-stream") + ";base64," + data;
  }
  if (!url) {
    const id = obj.id || obj.attachment_id || obj.attachmentId;
    const cardId = obj.card_id || obj.cardId;
    if (id && cardId) url = attachmentUrl(cardId, id);
  }
  return { name: String(name), url: url, mime: String(mime) };
}

function sessionAttachmentHtml(file, card) {
  const meta = sessionFileMeta(file);
  const id = file && typeof file === "object" ? (file.id || file.attachment_id || "") : "";
  if (!meta.url && id && card && card.id) meta.url = attachmentUrl(card.id, id);
  const isImage = /^image\//i.test(meta.mime) ||
    /^data:image\//i.test(meta.url) ||
    /\.(png|jpe?g|gif|webp|avif|svg)$/i.test(meta.name);
  const cls = "sv-attachment" + (isImage ? " sv-attachment-image" : " sv-attachment-file");
  const thumb = isImage && meta.url
    ? '<img class="sv-attachment-thumb" src="' + escapeHtml(meta.url) + '" alt="' +
      escapeHtml(meta.name) + '" loading="lazy">'
    : '<span class="sv-attachment-thumb sv-attachment-icon" aria-hidden="true">' +
      (isImage ? "▣" : "▤") + "</span>";
  const inner = thumb + '<span class="sv-attachment-name">' + escapeHtml(meta.name) + "</span>";
  if (meta.url) {
    return '<a class="' + cls + '" href="' + escapeHtml(meta.url) +
      '" target="_blank" rel="noreferrer noopener">' + inner + "</a>";
  }
  return '<span class="' + cls + '">' + inner + "</span>";
}

function sessionFileParts(msg) {
  if (!msg) return [];
  const out = [];
  const pushAll = (value) => {
    if (Array.isArray(value)) {
      for (const item of value) if (item) out.push(item);
    }
  };
  pushAll(msg.files);
  pushAll(msg.attachments);
  if (Array.isArray(msg.content)) {
    for (const part of msg.content) {
      if (part && typeof part === "object" && String(part.type || "").toLowerCase() === "file") {
        out.push(part);
      }
    }
  }
  return out;
}

function renderSessionTranscript(messages, container, card, options) {
  let el = null;
  if (typeof container === "string") el = $(container);
  else if (container) el = container;
  if (!el) el = $("session-viewer-body") || $("session-viewer");
  if (!el) return;
  const effectiveCard = card || currentCard;
  const gates = options || {};
  const rawList = Array.isArray(messages) ? messages : asArray(messages, ["messages", "data"]);
  const list = [...rawList].sort((a, b) => {
    const aCreated = a && a.time ? Number(a.time.created) : NaN;
    const bCreated = b && b.time ? Number(b.time.created) : NaN;
    if (Number.isFinite(aCreated) && Number.isFinite(bCreated)) {
      return aCreated - bCreated;
    }
    return 0;
  });
  let html = "";
  if (!list || list.length === 0) {
    html += '<p class="sv-empty">No messages yet.</p>';
  }
  for (const msg of (list || [])) {
    if (!msg) continue;
    const kind = String(msg.type || msg.role || "").toLowerCase();
    if (kind === "user") {
      const text = sessionTextOf(msg);
      html += '<div class="sv-user' + msgEnter("s:" + msg.id) + '"><div class="sv-user-bubble"><div class="sv-text">' +
        markdownLite(text) + "</div>";
      const files = sessionFileParts(msg);
      if (files.length > 0) {
        html += '<div class="sv-user-files">' +
          files.map((file) => sessionAttachmentHtml(file, effectiveCard)).join("") +
          "</div>";
      }
      html += "</div></div>";
    } else if (kind === "assistant") {
      const agent = msg.agent || msg.agent_slug || msg.agent_name || "";
      const modelRef = sessionModelRef(msg, effectiveCard);
      const timeLabel = sessionTimeLabel(msg);
      const metaParts = [];
      if (agent) metaParts.push(String(agent));
      if (modelRef) metaParts.push(String(modelRef));
      if (timeLabel) metaParts.push(String(timeLabel));
      html += '<div class="sv-assistant' + msgEnter("s:" + msg.id) + '">';
      if (metaParts.length > 0) {
        html += '<div class="sv-meta">' + escapeHtml(metaParts.join(" · ")) + "</div>";
      }
      if (Array.isArray(msg.content)) {
        for (const part of msg.content) {
          if (typeof part === "string") {
            html += '<div class="sv-text">' + markdownLite(part) + "</div>";
            continue;
          }
          if (!part || typeof part !== "object") continue;
          const partType = String(part.type || "").toLowerCase();
          const partText = part.text || part.content || "";
          if (partType === "text") {
            if (partText) html += '<div class="sv-text">' + markdownLite(partText) + "</div>";
          } else if (partType === "reasoning") {
            if (partText) {
              html += '<details class="sv-reasoning"><summary><span>Reasoning</span>' +
                '<span class="sv-reasoning-hint">click to read</span></summary>' +
                '<div class="sv-reasoning-body sv-text">' + markdownLite(partText) + "</div></details>";
            }
          } else if (partType === "tool") {
            html += sessionToolHtml(part);
          } else if (partType === "file") {
            html += '<div class="sv-user-files">' + sessionAttachmentHtml(part, effectiveCard) + "</div>";
          } else if (partType === "step-start" || partType === "step-finish") {
            // Streaming bookkeeping parts carry no user-facing content.
          } else {
            let raw = "";
            try { raw = JSON.stringify(part, null, 2); } catch (e) { raw = String(part); }
            html += '<details class="sv-unknown"><summary>Unsupported part: ' +
              escapeHtml(partType || "unknown") + '</summary><pre class="sv-tool-code">' +
              escapeHtml(raw) + "</pre></details>";
          }
        }
      } else {
        const text = sessionTextOf(msg);
        if (text) html += '<div class="sv-text">' + markdownLite(text) + "</div>";
      }
      html += "</div>";
    } else {
      const label = kind || "message";
      const otherText = sessionTextOf(msg);
      html += '<div class="sv-system' + msgEnter("s:" + msg.id) + '">' + escapeHtml(label) +
        (otherText ? " — " + escapeHtml(otherText) : "") + "</div>";
    }
  }
  // Pending permissions/questions belong at the point the transcript stopped,
  // not in a detached box above it. The containers are always present so the
  // surface can be filled after the (separate) permission/question fetches.
  html += '<div class="sv-inline-gates">' +
    '<div class="sv-inline-permissions"></div>' +
    '<div class="sv-inline-questions"></div>' +
    "</div>";
  el.innerHTML = html;
  fadeInNewChatMessages(el, ".sv-user, .sv-assistant, .sv-system");
  const permissionTarget = el.querySelector(".sv-inline-permissions");
  const questionTarget = el.querySelector(".sv-inline-questions");
  if (permissionTarget) {
    renderSessionPermissions(
      Array.isArray(gates.permissions) ? gates.permissions : [],
      effectiveCard && effectiveCard.id,
      permissionTarget
    );
  }
  if (questionTarget) {
    renderSessionQuestions(
      Array.isArray(gates.questions) ? gates.questions : [],
      effectiveCard,
      questionTarget
    );
  }
}

function renderSessionPermissions(list, cardId, container) {
  const target = typeof container === "string"
    ? $(container)
    : (container || $("session-inline-permissions") || $("session-permissions"));
  if (!target) return;
  target.innerHTML = "";
  const permissions = Array.isArray(list) ? list : asArray(list, ["permissions", "data"]);
  if (!permissions || permissions.length === 0) return;
  const effectiveCardId =
    cardId || lastSessionCardId || (currentCard && currentCard.id);
  for (const perm of permissions) {
    if (!perm || typeof perm !== "object") continue;
    const sessionID =
      perm.sessionID || perm.sessionId || perm.session_id ||
      lastSessionSessionId || (currentCard && currentCard.session_id) || "";
    const requestId =
      perm.id || perm.requestID || perm.requestId || perm.request_id || "";
    const box = document.createElement("div");
    box.className = "permission-request session-permission sv-inline-gate";

    const heading = document.createElement("div");
    heading.className = "sv-inline-gate-heading";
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
      btn.textContent = label;
      btn.addEventListener("click", async () => {
        try {
          await fetchJson(
            `/api/opencode/permissions/${encodeURIComponent(sessionID)}/${encodeURIComponent(requestId)}/reply`,
            jsonOptions("POST", { reply: reply })
          );
          // Refresh both the inline gate and the sidebar inbox so the same
          // request can never be answered twice from stale surfaces.
          await Promise.all([
            loadSessionMessages(effectiveCardId).catch(() => {}),
            loadPermissions().catch(() => {}),
          ]);
        } catch (e) {
          setMessage("Failed to reply to permission: " + e.message);
        }
      });
      actions.appendChild(btn);
    }
    box.appendChild(actions);
    target.appendChild(box);
  }
}

function sessionQuestionSessionId(question) {
  if (!question || typeof question !== "object") return "";
  return String(
    question.sessionID || question.sessionId || question.session_id ||
    (question.session && (question.session.id || question.session.sessionID)) || ""
  );
}

function renderSessionQuestions(list, card, container) {
  const target = typeof container === "string"
    ? $(container)
    : (container || $("session-inline-questions") || $("questions-list"));
  if (!target) return;
  target.innerHTML = "";
  const questions = Array.isArray(list) ? list : asArray(list, ["questions", "forms"]);
  if (!questions || questions.length === 0) return;
  const sessionID = String(
    (card && card.session_id) || lastSessionSessionId ||
    (currentCard && currentCard.session_id) || ""
  );
  const cardId = card && card.id ? card.id : (currentCard && currentCard.id);
  const filtered = sessionID
    ? questions.filter((question) => sessionQuestionSessionId(question) === sessionID)
    : questions;
  for (const question of filtered) {
    if (!question || typeof question !== "object") continue;
    target.appendChild(renderQuestion(question, {
      inline: true,
      onAnswered: async () => {
        if (cardId) await loadSessionMessages(cardId).catch(() => {});
      },
    }));
  }
}

function updateSessionWaitingState(permissions, questions) {
  const viewer = $("session-viewer");
  const statusEl = $("session-viewer-status");
  const input = $("session-chat-input");
  const perms = Array.isArray(permissions) ? permissions : [];
  const qs = Array.isArray(questions) ? questions : [];
  let state = "";
  let text = "";
  let placeholder = "Message the session...";
  if (perms.length > 0) {
    const first = perms[0] || {};
    const action = first.action || first.permission || first.type || "";
    state = "permission";
    text = "⏸ Waiting for permission" + (action ? ": " + action : "");
    placeholder = "Answer the permission above to continue…";
  } else if (qs.length > 0) {
    const first = qs[0] || {};
    const title = first.title || first.header || "";
    state = "question";
    text = "⏸ Waiting for your answer" + (title && title !== "Questions" ? ": " + title : "");
    placeholder = "Answer the agent's question above to continue…";
  }
  if (viewer) {
    viewer.classList.toggle("waiting-for-input", !!state);
    if (state) viewer.dataset.waiting = state;
    else delete viewer.dataset.waiting;
  }
  if (statusEl) {
    statusEl.hidden = !state;
    statusEl.textContent = text;
    statusEl.classList.toggle("sv-waiting-question", state === "question");
    statusEl.classList.toggle("sv-waiting-permission", state === "permission");
  }
  if (input) input.placeholder = placeholder;
}

function updateCoordinatorWaitingState(permissions, questions) {
  const section = $("coordinator-chat-section");
  const statusEl = $("coordinator-chat-status");
  const input = $("coordinator-chat-input");
  const perms = Array.isArray(permissions) ? permissions : [];
  const qs = Array.isArray(questions) ? questions : [];
  let state = "";
  let text = "";
  let placeholder = "Ask the coordinator…";
  if (perms.length > 0) {
    const first = perms[0] || {};
    const action = first.action || first.permission || first.type || "";
    state = "permission";
    text = "⏸ Waiting for permission" + (action ? ": " + action : "");
    placeholder = "Answer the permission above to continue…";
  } else if (qs.length > 0) {
    const first = qs[0] || {};
    const title = first.title || first.header || "";
    state = "question";
    text = "⏸ Waiting for your answer" + (title && title !== "Questions" ? ": " + title : "");
    placeholder = "Answer the agent's question above to continue…";
  }
  if (section) {
    section.classList.toggle("waiting-for-input", !!state);
    if (state) section.dataset.waiting = state;
    else delete section.dataset.waiting;
  }
  if (statusEl) {
    statusEl.hidden = !state;
    statusEl.textContent = text;
    statusEl.classList.toggle("sv-waiting-question", state === "question");
    statusEl.classList.toggle("sv-waiting-permission", state === "permission");
  }
  if (input) input.placeholder = placeholder;
}

async function loadSessionMessages(cardId) {
  const id = cardId || lastSessionCardId || (currentCard && currentCard.id);
  if (!id) return;
  lastSessionCardId = id;
  const viewer = $("session-viewer");
  if (viewer) viewer.hidden = false;
  const cardForHeader = (currentCard && String(currentCard.id) === String(id)) ? currentCard : null;
  lastSessionSessionId = String((cardForHeader && cardForHeader.session_id) || "");
  const sessionIdEl = $("session-viewer-session-id");
  if (sessionIdEl) {
    sessionIdEl.textContent = lastSessionSessionId;
  }
  const agentModelEl = $("session-viewer-agent-model");
  if (agentModelEl && cardForHeader) {
    const slug = cardForHeader.agent_slug || cardForHeader.agent_id || "";
    const modelLabel = cardForHeader.agent_model_id
      ? formatProviderModel(cardForHeader.agent_provider_id, cardForHeader.agent_model_id, cardForHeader.agent_variant)
      : "";
    agentModelEl.textContent = [slug, modelLabel].filter(Boolean).join(" · ");
  }
  const bodyEl = $("session-viewer-body") || viewer;
  let messages = [];
  let sessionPermissions = [];
  let sessionQuestions = [];
  try {
    const data = await fetchJson(`/api/cards/${id}/messages`);
    messages = Array.isArray(data) ? data : asArray(data, ["messages", "data"]);
  } catch (e) {
    if (bodyEl) {
      bodyEl.innerHTML = '<div class="sv-error">' +
        escapeHtml("Failed to load session messages: " + e.message) + "</div>";
    }
    setMessage("Failed to load session messages: " + e.message);
    return;
  }
  const [permissionResult, questionResult] = await Promise.allSettled([
    fetchJson(`/api/cards/${id}/session-permissions`),
    fetchJson("/api/opencode/questions"),
  ]);
  if (permissionResult.status === "fulfilled") {
    const permissionData = permissionResult.value;
    sessionPermissions = Array.isArray(permissionData)
      ? permissionData
      : asArray(permissionData, ["permissions", "data"]);
  }
  if (questionResult.status === "fulfilled") {
    const questionData = questionResult.value;
    const allQuestions = Array.isArray(questionData)
      ? questionData
      : asArray(questionData, ["questions", "forms"]);
    sessionQuestions = lastSessionSessionId
      ? allQuestions.filter((question) => sessionQuestionSessionId(question) === lastSessionSessionId)
      : [];
  }
  renderSessionTranscript(messages, bodyEl, cardForHeader || currentCard, {
    permissions: sessionPermissions,
    questions: sessionQuestions,
  });
  updateSessionWaitingState(sessionPermissions, sessionQuestions);
  if (bodyEl) bodyEl.scrollTop = bodyEl.scrollHeight;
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
    if (!lastSessionCardId) return;
    if (currentCard && String(currentCard.id) !== String(lastSessionCardId)) return;
    loadSessionMessages(lastSessionCardId);
  }, 5000);
}

function closeSessionViewer() {
  const viewer = $("session-viewer");
  if (viewer) viewer.hidden = true;
  stopSessionViewerAutoRefresh();
}

function openSessionViewer() {
  if (!currentCard) return;
  const viewer = $("session-viewer");
  if (viewer) viewer.hidden = false;
  loadSessionMessages(currentCard.id);
  startSessionViewerAutoRefresh();
  const bodyEl = $("session-viewer-body");
  if (bodyEl) bodyEl.scrollTop = bodyEl.scrollHeight;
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
  $("drawer-interrupt-btn").hidden = true;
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

  $("drawer-title").value = opts.title || "";
  $("drawer-description").value = opts.description || "";
  const priorityEl = $("drawer-priority");
  priorityEl.value = opts.priority || "medium";
  $("drawer-labels").value =
    opts.labelsText || labelsToText(opts.labels) || "sessions, ai";
  loadAgentsForDrawer(null).catch(() => {});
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

  stopSessionViewerAutoRefresh();
  stopLandingPoll();
  updateDrawerLandingRow(null);
  closeSessionViewer();
  $("session-diff").textContent = "";
  $("drawer-output").textContent = "";
  $("card-drawer").hidden = false;
  resetCreateTaskButton();
  const titleEl = $("drawer-title");
  if (titleEl) titleEl.focus();
}

async function createTaskFromSession() {
  if (!currentCard || !currentCard.session_id) {
    setMessage("No session to create a task from.");
    return;
  }
  const sourceCard = currentCard;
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
  let data;
  try {
    data = await fetchJson(`/api/projects/${pid}/agents`);
  } catch (e) {
    setMessage("Failed to load agents: " + e.message);
    return;
  }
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

  const importBtn = document.createElement("button");
  importBtn.type = "button";
  importBtn.textContent = "Import";
  importBtn.addEventListener("click", async () => {
    if (!slug) return;
    try {
      await fetchJson(`/api/projects/${projectId}/agents/from-opencode`, jsonOptions("POST", { slug: slug }));
      await loadAgents(projectId);
    } catch (e) {
      setMessage("Failed to import global agent: " + e.message);
    }
  });
  box.appendChild(document.createTextNode(" "));
  box.appendChild(importBtn);
  return box;
}

function renderAgent(agent, projectId) {
  const box = document.createElement("div");
  box.className = "agent-profile";

  const title = document.createElement("strong");
  title.textContent = agent.slug || agent.name || agent.id;
  box.appendChild(title);

  const details = document.createElement("div");
  const bits = [];
  if (agent.description) bits.push(agent.description);
  if (agent.provider_id || agent.model_id) {
    bits.push([agent.provider_id, agent.model_id].filter(Boolean).join("/"));
  }
  if (agent.permission_preset) bits.push("permissions: " + agent.permission_preset);
  if (agent.max_concurrent !== undefined && agent.max_concurrent !== null) {
    bits.push("max_concurrent: " + agent.max_concurrent);
  }
  if (agent.color) bits.push("color: " + agent.color);
  const tags = parseCommaList(labelsToText(agent.tags));
  if (tags.length) bits.push("tags: " + tags.join(", "));
  details.textContent = bits.join(" · ");
  box.appendChild(details);

  const modelBadge = document.createElement("span");
  modelBadge.className = "badge agent-model-badge";
  modelBadge.textContent =
    agent.provider_id || agent.model_id
      ? formatProviderModel(agent.provider_id, agent.model_id, agent.variant)
      : "default model";
  box.appendChild(modelBadge);

  const actions = document.createElement("div");
  actions.className = "agent-actions";

  const enabledLabel = document.createElement("label");
  enabledLabel.style.flexDirection = "row";
  enabledLabel.style.alignItems = "center";
  const enabledToggle = document.createElement("input");
  enabledToggle.type = "checkbox";
  enabledToggle.checked = !!agent.enabled;
  enabledToggle.title = "Enabled";
  const enabledText = document.createElement("span");
  enabledText.textContent = "Enabled";
  enabledLabel.append(enabledToggle, enabledText);

  const toggleBtn = document.createElement("button");
  toggleBtn.type = "button";
  toggleBtn.textContent = agent.enabled ? "Disable" : "Enable";
  async function applyEnabled(flag) {
    try {
      await fetchJson(`/api/projects/${projectId}/agents/${agent.id}`,
        jsonOptions("PATCH", { enabled: flag }));
      await loadAgents(projectId);
    } catch (e) {
      setMessage("Failed to update agent: " + e.message);
    }
  }
  enabledToggle.addEventListener("change", () => applyEnabled(enabledToggle.checked));
  toggleBtn.addEventListener("click", () => applyEnabled(!agent.enabled));

  const cloneBtn = document.createElement("button");
  cloneBtn.type = "button";
  cloneBtn.className = "agent-clone-btn";
  cloneBtn.textContent = "Clone";
  cloneBtn.title = "Clone this agent, pre-filling the form below so its settings (e.g. model) can be changed";
  cloneBtn.addEventListener("click", () => startAgentClone(agent));

  const deleteBtn = document.createElement("button");
  deleteBtn.type = "button";
  deleteBtn.className = "danger";
  deleteBtn.textContent = "Delete";
  deleteBtn.addEventListener("click", async () => {
    if (!confirm("Delete agent " + (agent.slug || agent.id) + "?")) return;
    try {
      await fetchJson(`/api/projects/${projectId}/agents/${agent.id}`, { method: "DELETE" });
      await loadAgents(projectId);
    } catch (e) {
      setMessage("Failed to delete agent: " + e.message);
    }
  });

  actions.append(enabledLabel, toggleBtn, cloneBtn, deleteBtn);
  box.appendChild(actions);
  return box;
}

function suggestedCloneSlug(slug) {
  const base = String(slug || "").trim();
  return base ? base + "-copy" : "agent-copy";
}

// Leave clone mode: back to plain "Create agent" submission.
function clearAgentCloneMode() {
  cloningAgentId = null;
  cloningAgentSlug = null;
  const titleEl = $("agent-form-title");
  if (titleEl) titleEl.textContent = "Create agent";
  const submitBtn = $("agent-form-submit-btn");
  if (submitBtn) submitBtn.textContent = "Create agent";
  const sourceEl = $("agent-clone-source");
  if (sourceEl) {
    sourceEl.hidden = true;
    sourceEl.textContent = "";
  }
  const cancelBtn = $("agent-clone-cancel-btn");
  if (cancelBtn) cancelBtn.hidden = true;
}

// Prepare a clone of `agent`: copy all of its settings into the
// create-agent form (with a suggested `<slug>-copy` slug) so the user can
// review and change them — e.g. pick a different model — before submitting.
function startAgentClone(agent) {
  if (!agent || !agent.id) return;
  cloningAgentId = agent.id;
  cloningAgentSlug = agent.slug || agent.name || agent.id;

  const providerId = agent.provider_id || "";
  const modelId = agent.model_id || "";
  const tags = parseCommaList(labelsToText(agent.tags));

  $("agent-slug").value = suggestedCloneSlug(agent.slug || agent.name);
  $("agent-description").value = agent.description || "";
  $("agent-provider").value = providerId;
  $("agent-model").value = modelId;
  // Populate the model select for the cloned provider, then re-apply the
  // provider/model selections (populate* preserves the manual inputs too).
  populateModelSelect(providerId);
  if ($("agent-provider-select")) $("agent-provider-select").value = providerId;
  if ($("agent-model-select")) $("agent-model-select").value = modelId;
  $("agent-provider").value = providerId;
  $("agent-model").value = modelId;
  $("agent-variant").value = agent.variant || "";
  $("agent-system").value = agent.system || "";
  $("agent-permission-preset").value = agent.permission_preset || "edit";
  $("agent-color").value = agent.color || "";
  $("agent-max-concurrent").value =
    agent.max_concurrent !== undefined && agent.max_concurrent !== null
      ? String(agent.max_concurrent)
      : "3";
  $("agent-tags").value = tags.join(", ");
  updateAgentModelPreview();

  const titleEl = $("agent-form-title");
  if (titleEl) titleEl.textContent = "Clone agent";
  const submitBtn = $("agent-form-submit-btn");
  if (submitBtn) submitBtn.textContent = "Create clone";
  const sourceEl = $("agent-clone-source");
  if (sourceEl) {
    sourceEl.hidden = false;
    sourceEl.textContent =
      "Cloning " + cloningAgentSlug + " — change any settings (e.g. the model) and submit to create the copy.";
  }
  const cancelBtn = $("agent-clone-cancel-btn");
  if (cancelBtn) cancelBtn.hidden = false;

  const form = $("create-agent-form");
  if (form && typeof form.scrollIntoView === "function") {
    form.scrollIntoView({ behavior: "smooth", block: "start" });
  }
  const slugEl = $("agent-slug");
  if (slugEl) {
    slugEl.focus();
    if (typeof slugEl.select === "function") slugEl.select();
  }
  setMessage("Cloning agent " + cloningAgentSlug + ": review or change its settings below, then submit.");
}

async function loadProvidersAndModels(projectId) {
  const pid = projectId || currentProjectId;
  if (!pid) return;
  try {
    const providersData = await fetchJson(`/api/projects/${pid}/opencode/providers`);
    allProviders = asArray(providersData, ["providers"]);
  } catch (e) {
    allProviders = [];
  }
  try {
    const modelsData = await fetchJson(`/api/projects/${pid}/opencode/models`);
    allModels = asArray(modelsData, ["models"]);
  } catch (e) {
    allModels = [];
  }
  populateProviderSelect();
  populateModelSelect($("agent-provider-select").value || $("agent-provider").value || "");
}

function populateProviderSelect() {
  const select = $("agent-provider-select");
  const manual = $("agent-provider");
  const previous = manual.value || select.value || "";
  select.innerHTML = "";
  const placeholder = document.createElement("option");
  placeholder.value = "";
  placeholder.textContent = allProviders.length ? "Select provider…" : "(no providers; type manually)";
  select.appendChild(placeholder);
  for (const provider of allProviders) {
    const value = provider.id || provider.providerID || provider.name || "";
    if (!value) continue;
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = provider.name || value;
    select.appendChild(opt);
  }
  if (previous) select.value = previous;
}

function populateModelSelect(providerId) {
  const select = $("agent-model-select");
  const manual = $("agent-model");
  const previous = manual.value || select.value || "";
  select.innerHTML = "";
  const placeholder = document.createElement("option");
  placeholder.value = "";
  placeholder.textContent = allModels.length ? "Select model…" : "(no models; type manually)";
  select.appendChild(placeholder);
  const filtered = allModels.filter((model) => {
    const owner = model.providerID || model.providerId || model.provider_id;
    if (!providerId || !owner) return true;
    return owner === providerId;
  });
  for (const model of filtered) {
    const value = model.modelID || model.modelId || model.model_id || model.id || "";
    if (!value) continue;
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = model.name || value;
    select.appendChild(opt);
  }
  if (previous) select.value = previous;
}

function updateAgentModelPreview() {
  const el = $("agent-model-preview");
  if (!el) return;
  const providerEl = $("agent-provider");
  const providerSelect = $("agent-provider-select");
  const modelEl = $("agent-model");
  const modelSelect = $("agent-model-select");
  const variantEl = $("agent-variant");
  const provider =
    ((providerEl && providerEl.value) || (providerSelect && providerSelect.value) || "").trim();
  const model =
    ((modelEl && modelEl.value) || (modelSelect && modelSelect.value) || "").trim();
  const variant = variantEl ? variantEl.value.trim() : "";
  const label =
    provider || model
      ? formatProviderModel(provider || null, model || null, variant || null)
      : "default model";
  el.textContent = "Will run: " + label;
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
    return;
  }
  const permissions = asArray(data, ["permissions", "requests"]);
  listEl.innerHTML = "";
  if (permissions.length === 0) {
    const empty = document.createElement("p");
    empty.textContent = "No pending permissions.";
    listEl.appendChild(empty);
    updateInboxCountBadge("permissions-count-badge", 0);
    return;
  }
  for (const perm of permissions) {
    listEl.appendChild(renderPermission(perm));
  }
  updateInboxCountBadge("permissions-count-badge", permissions.length);
}

function renderPermission(perm) {
  const box = document.createElement("div");
  box.className = "permission-request";
  const sessionID = perm.sessionID || perm.sessionId || perm.session_id || "";
  const requestId = perm.id || perm.requestID || perm.requestId || perm.request_id || "";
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
    return;
  }
  const questions = asArray(data, ["questions", "forms"]);
  listEl.innerHTML = "";
  if (questions.length === 0) {
    const empty = document.createElement("p");
    empty.textContent = "No pending agent questions.";
    listEl.appendChild(empty);
    updateInboxCountBadge("questions-count-badge", 0);
    return;
  }
  for (const question of questions) {
    listEl.appendChild(renderQuestion(question));
  }
  updateInboxCountBadge("questions-count-badge", questions.length);
}

function renderQuestion(question, options) {
  const opts = options || {};
  const box = document.createElement("div");
  box.className = "agent-question question-request" + (opts.inline ? " sv-inline-gate" : "");
  const sessionID = question.sessionID || question.sessionId || question.session_id || "";
  const requestId = question.id || question.requestID || question.requestId || "";

  const heading = document.createElement("div");
  heading.className = "sv-inline-gate-heading";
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
    label.className = "agent-question-label";
    label.textContent = [field.title, field.text].filter(Boolean).join(": ") || "Answer";
    wrap.appendChild(label);

    const optionsList = (field.options || [])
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
    if (optionsList.length > 0) {
      selector = document.createElement("select");
      selector.className = "question-options";
      const emptyOpt = document.createElement("option");
      emptyOpt.value = "";
      emptyOpt.textContent = "(choose…)";
      selector.appendChild(emptyOpt);
      for (const option of optionsList) {
        const opt = document.createElement("option");
        opt.value = option.value;
        opt.textContent = option.label;
        selector.appendChild(opt);
      }
      wrap.appendChild(selector);
      customInput = document.createElement("input");
      customInput.type = "text";
      customInput.className = "question-free-text";
      customInput.placeholder = "Or type a custom answer…";
      wrap.appendChild(customInput);
    } else {
      selector = document.createElement("input");
      selector.type = "text";
      selector.className = "question-free-text";
      wrap.appendChild(selector);
    }
    box.appendChild(wrap);
    answerGetters[field.key] = () =>
      customInput && customInput.value.trim()
        ? customInput.value.trim()
        : String(selector.value || "").trim();
  }

  const raw = document.createElement("details");
  raw.className = "question-raw";
  const rawSummary = document.createElement("summary");
  rawSummary.textContent = "Raw request";
  const detail = document.createElement("pre");
  detail.className = "output";
  detail.textContent = JSON.stringify(question, null, 2);
  raw.appendChild(rawSummary);
  raw.appendChild(detail);
  box.appendChild(raw);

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
      if (opts.onAnswered) await opts.onAnswered();
      if (currentProjectId) await loadBoard(currentProjectId);
    } catch (e) {
      setMessage("Failed to answer agent question: " + e.message);
    }
  });
  actions.appendChild(answerBtn);
  box.appendChild(actions);
  return box;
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

// ---------------------------------------------------------------- wiring

function wireEvents() {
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
      await loadProjects();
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
      await loadProjects();
    } catch (e) {
      setMessage("Failed to create project: " + e.message);
    }
  });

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
      if (!currentProjectId || isAllProjectsView) {
        setMessage("Select a project first (Coordinator Chat is per-project, not available in the All projects view).");
        return;
      }
      const input = $("coordinator-chat-input");
      const message = input ? input.value.trim() : "";
      if (!message) return;
      const files = pendingChatAttachments.slice();
      if (input) input.value = "";
      pendingChatAttachments = [];
      renderChatAttachmentChips();
      const attachInput = $("chat-attach-input");
      if (attachInput) attachInput.value = "";
      // While a send is in flight, queue instead of disabling the
      // form; queued messages flush sequentially on completion.
      if (coordinatorChatSendInFlight) {
        queueChatMessage(message, files);
        return;
      }
      await sendCoordinatorChatMessage(message, files);
      if (input) input.focus();
    });
  }

  const coordinatorChatInterruptBtn = $("coordinator-chat-interrupt-btn");
  if (coordinatorChatInterruptBtn) {
    coordinatorChatInterruptBtn.addEventListener("click", async () => {
      if (!currentProjectId || isAllProjectsView) return;
      try {
        await fetchJson(
          `/api/projects/${currentProjectId}/coordinator-chat/interrupt`,
          jsonOptions("POST", {})
        );
        setMessage("Coordinator Chat interrupted.");
      } catch (e) {
        setMessage("Failed to interrupt Coordinator Chat: " + e.message);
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
    });
  }

  const coordinatorChatClearBtn = $("coordinator-chat-clear-btn");
  if (coordinatorChatClearBtn) {
    coordinatorChatClearBtn.addEventListener("click", async () => {
      if (!currentProjectId || isAllProjectsView) {
        setMessage("Select a project first (Coordinator Chat is per-project, not available in the All projects view).");
        return;
      }
      if (!confirm("Clear this coordinator chat? This will delete all messages in this chat.")) return;
      try {
        await fetchJson(`/api/projects/${currentProjectId}/coordinator-chat`, { method: "DELETE" });
        await loadCoordinatorChat(currentProjectId);
        setMessage("Coordinator Chat cleared.");
      } catch (e) {
        setMessage("Failed to clear Coordinator Chat: " + e.message);
      }
    });
  }

  const chatProviderSelect = $("chat-provider-select");
  if (chatProviderSelect) {
    chatProviderSelect.addEventListener("change", (event) => {
      populateChatModelSelect(event.target.value, "");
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
      try {
        const settings = await fetchJson(
          `/api/projects/${currentProjectId}/coordinator-chat/settings`,
          jsonOptions("PUT", {
            provider_id: providerId || null,
            model_id: modelId || null,
            variant: variant || null,
            agent_slug: agentSlug || null,
          })
        );
        if (settings && typeof settings === "object") {
          populateChatProviderSelect(settings.provider_id || "");
          populateChatModelSelect(settings.provider_id || "", settings.model_id || "");
          if (variantEl) variantEl.value = settings.variant || "";
          if ("agent_slug" in settings) populateChatAgentSelect(settings.agent_slug || "");
        }
        setMessage("Coordinator Chat model saved.");
      } catch (e) {
        setMessage("Failed to save Coordinator Chat model: " + e.message);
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

  const allProjectsBtn = $("all-projects-btn");
  if (allProjectsBtn) {
    allProjectsBtn.addEventListener("click", () => {
      selectAllProjects();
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

  $("agent-provider-select").addEventListener("change", (event) => {
    $("agent-provider").value = event.target.value;
    populateModelSelect(event.target.value);
    updateAgentModelPreview();
  });
  $("agent-model-select").addEventListener("change", (event) => {
    $("agent-model").value = event.target.value;
    updateAgentModelPreview();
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
  for (const id of [
    "agent-provider-select",
    "agent-provider",
    "agent-model-select",
    "agent-model",
    "agent-variant",
  ]) {
    const el = $(id);
    if (!el) continue;
    el.addEventListener("input", updateAgentModelPreview);
    el.addEventListener("change", updateAgentModelPreview);
  }
  updateAgentModelPreview();

  const cloneCancelBtn = $("agent-clone-cancel-btn");
  if (cloneCancelBtn) {
    cloneCancelBtn.addEventListener("click", () => {
      $("create-agent-form").reset();
      $("agent-max-concurrent").value = "3";
      clearAgentCloneMode();
      populateModelSelect("");
      updateAgentModelPreview();
      setMessage("Clone cancelled.");
    });
  }

  $("create-agent-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!currentProjectId || isAllProjectsView) {
      setMessage("Select a project first.");
      return;
    }
    const providerId =
      $("agent-provider").value.trim() || $("agent-provider-select").value.trim();
    const modelId =
      $("agent-model").value.trim() || $("agent-model-select").value.trim();
    const maxConcurrent = parseInt($("agent-max-concurrent").value, 10);
    const payload = {
      slug: $("agent-slug").value.trim(),
      description: $("agent-description").value,
      provider_id: providerId || null,
      model_id: modelId || null,
      variant: $("agent-variant").value.trim() || null,
      system: $("agent-system").value,
      permission_preset: $("agent-permission-preset").value,
      color: $("agent-color").value.trim() || null,
      max_concurrent: Number.isFinite(maxConcurrent) ? maxConcurrent : 3,
      tags: parseCommaList($("agent-tags").value),
    };
    const isClone = !!cloningAgentId;
    const cloneSourceSlug = cloningAgentSlug;
    try {
      if (isClone) {
        await fetchJson(
          `/api/projects/${currentProjectId}/agents/${cloningAgentId}/clone`,
          jsonOptions("POST", payload));
      } else {
        await fetchJson(`/api/projects/${currentProjectId}/agents`, jsonOptions("POST", payload));
      }
      event.target.reset();
      $("agent-max-concurrent").value = "3";
      clearAgentCloneMode();
      updateAgentModelPreview();
      await loadAgents(currentProjectId);
      if (isClone) {
        setMessage("Cloned agent " + (cloneSourceSlug || "") + " as " + payload.slug + ".");
      }
    } catch (e) {
      setMessage((isClone ? "Failed to clone agent: " : "Failed to create agent: ") + e.message);
    }
  });

  // Drawer buttons.
  $("drawer-close-btn").addEventListener("click", closeDrawer);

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
    const approveBtn = $("drawer-approve-btn");
    approveBtn.disabled = true;
    approveBtn.textContent = "Landing…";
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
      approveBtn.disabled = false;
      approveBtn.textContent = "Approve";
      return;
    }
    if (res.status === 202 || (data && data.status === "landing")) {
      setMessage("Landing started — merging branch and running tests…");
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
      setMessage("Landing in progress — merging ticket branch and running tests…");
      pollLanding(cardId);
      return;
    }
    if (!res.ok) {
      const msg = (data && data.error) || res.statusText || ("HTTP " + res.status);
      setMessage("Action failed: " + msg);
      approveBtn.disabled = false;
      approveBtn.textContent = "Approve";
      return;
    }
    // Immediate Done (no-worktree path): existing behaviour.
    closeDrawer();
    await loadBoard(currentProjectId);
  });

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
    viewSessionBtn.addEventListener("click", async () => {
      if (!currentCard) return;
      const viewer = $("session-viewer");
      if (viewer) viewer.hidden = false;
      if (viewer) viewer.scrollIntoView({ behavior: "smooth", block: "start" });
      await loadSessionMessages(currentCard.id);
      startSessionViewerAutoRefresh();
      const bodyEl = $("session-viewer-body");
      if (bodyEl) bodyEl.scrollTop = bodyEl.scrollHeight;
    });
  }

  const sessionRefreshBtn = $("session-viewer-refresh-btn");
  if (sessionRefreshBtn) {
    sessionRefreshBtn.addEventListener("click", async () => {
      const id = lastSessionCardId || (currentCard && currentCard.id);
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

  const sessionChatInput = $("session-chat-input");
  const sessionChatSendBtn = $("session-chat-send-btn");
  async function sendSessionChat() {
    if (!currentCard) return;
    const inputEl = $("session-chat-input");
    const text = inputEl ? inputEl.value : "";
    if (!text.trim()) return;
    try {
      await fetchJson(`/api/cards/${currentCard.id}/session-prompt`, jsonOptions("POST", { text }));
      if (inputEl) inputEl.value = "";
      await loadSessionMessages(currentCard.id);
      const bodyEl = $("session-viewer-body");
      if (bodyEl) bodyEl.scrollTop = bodyEl.scrollHeight;
    } catch (e) {
      setMessage("Failed to send session message: " + e.message);
    }
  }
  if (sessionChatSendBtn) {
    sessionChatSendBtn.addEventListener("click", () => { sendSessionChat(); });
  }
  if (sessionChatInput) {
    sessionChatInput.addEventListener("keydown", (event) => {
      if (event.key === "Enter" && !event.shiftKey) {
        event.preventDefault();
        sendSessionChat();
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

wireEvents();
boot();

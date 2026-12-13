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
let sessionViewerTimer = null;
let liveSocket = null;
let liveReconnectDelayMs = 1000;
let liveReconnectTimer = null;
let liveDebounceTimer = null;
let livePendingEvent = null;
let liveIntentionalClose = false;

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
  // Card JSON carries agent_provider_id / agent_model_id / agent_variant
  // resolved from the assigned agent, else the pinned agent, else null.
  return card.agent_model_id
    ? formatProviderModel(card.agent_provider_id, card.agent_model_id, card.agent_variant)
    : "default model";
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
    if (!currentProjectId || !projectId || String(projectId) === String(currentProjectId)) {
      await loadBoard(currentProjectId);
      await loadCoordinatorStatus();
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
      }
    }
  }, 250);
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
    if (data && data.type === "board_changed") {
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
  const list = $("projects-list");
  list.innerHTML = "";
  for (const project of projects) {
    const li = document.createElement("li");
    const btn = document.createElement("button");
    btn.type = "button";
    btn.textContent = project.name || project.directory || project.id;
    if (project.id === currentProjectId) btn.classList.add("active");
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
  if (!currentProjectId && projects.length > 0) {
    await selectProject(projects[0].id);
  } else if (currentProjectId) {
    // Re-mark active after a reload.
    for (const btn of list.querySelectorAll("button")) {
      if (btn.textContent === ((projects.find((p) => p.id === currentProjectId) || {}).name)) {
        btn.classList.add("active");
      }
    }
  }
}

async function selectProject(projectId) {
  currentProjectId = projectId;
  // Refresh active highlight.
  const raw = await fetchJson("/api/projects").catch(() => null);
  const projects = asArray(raw, ["projects"]);
  const current = projects.find((p) => p.id === projectId);
  $("board-title").textContent = current
    ? (current.name || "Board") + (current.is_git === false ? " — not a git repo" : "")
    : "Board";
  for (const btn of $("projects-list").querySelectorAll("button")) {
    btn.classList.toggle("active", !!current && btn.textContent === current.name);
  }
  await loadBoard(projectId);
  await loadAgents(projectId);
  await loadProvidersAndModels(projectId);
  await loadCoordinatorChat(projectId);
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

async function loadCoordinatorChat(projectId) {
  const pid = projectId || currentProjectId;
  if (!pid) return;
  const listEl = $("coordinator-chat-messages");
  if (!listEl) return;
  try {
    const data = await fetchJson(`/api/projects/${pid}/coordinator-chat/messages`);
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
  } catch (e) {
    setMessage("Failed to load Coordinator Chat: " + e.message);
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

async function loadCoordinatorChatSettings(projectId) {
  const pid = projectId || currentProjectId;
  if (!pid) return;
  try {
    const settings = await fetchJson(`/api/projects/${pid}/coordinator-chat/settings`);
    await loadProvidersAndModels(pid);
    populateChatProviderSelect(settings.provider_id || "");
    populateChatModelSelect(settings.provider_id || "", settings.model_id || "");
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

// ---------------------------------------------------------------- board

async function loadBoard(projectId) {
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
}

function boardLists(data) {
  if (data && Array.isArray(data.lists)) return data.lists;
  if (data && data.data && Array.isArray(data.data.lists)) return data.data.lists;
  return asArray(data, ["lists"]);
}

function renderBoard(data) {
  const columnsEl = $("board-columns");
  columnsEl.innerHTML = "";
  const lists = boardLists(data);
  for (const list of lists) {
    const column = document.createElement("section");
    column.className = "column";
    column.dataset.listId = list.id;
    column.dataset.kind = list.kind || "";
    column.setAttribute("data-list-id", list.id);
    column.setAttribute("data-kind", list.kind || "");

    const heading = document.createElement("h3");
    const nameSpan = document.createElement("span");
    nameSpan.textContent = list.name || list.kind || "List";
    const kindBadge = document.createElement("span");
    kindBadge.className = "badge kind";
    kindBadge.textContent = list.kind || "";
    heading.append(nameSpan, kindBadge);
    column.appendChild(heading);

    const cardsEl = document.createElement("div");
    cardsEl.className = "cards";
    const cards = Array.isArray(list.cards) ? list.cards : asArray(list, ["cards"]);
    for (const card of cards) {
      cardsEl.appendChild(renderCard(card));
    }
    column.appendChild(cardsEl);

    // Drag & drop: highlight on dragover, perform move on drop.
    column.addEventListener("dragover", (event) => {
      event.preventDefault();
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
      try {
        await fetchJson(`/api/cards/${cardId}`, jsonOptions("PATCH", { list_id: list.id }));
        await loadBoard(currentProjectId);
      } catch (e) {
        setMessage("Failed to move card: " + e.message);
      }
    });

    // Per-column quick-add.
    const quickAdd = document.createElement("div");
    quickAdd.className = "quick-add";
    const input = document.createElement("input");
    input.type = "text";
    input.placeholder = "New card title…";
    const addBtn = document.createElement("button");
    addBtn.type = "button";
    addBtn.textContent = "Add";
    async function submitQuickAdd() {
      const title = input.value.trim();
      if (!title || !currentProjectId) return;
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
          card.agent_provider_id || card.agent_model_id);
        let agentLabel;
        if (!hasAgent) {
          agentLabel = "unassigned";
        } else {
          const displaySlug = slug ||
            (card.pinned_agent_id ? "pinned agent" : card.agent_id || "agent");
          const modelLabel = card.agent_model_id
            ? formatProviderModel(card.agent_provider_id, card.agent_model_id, card.agent_variant)
            : "default model";
          agentLabel = displaySlug + " · " + modelLabel;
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

function renderCard(card) {
  const el = document.createElement("article");
  el.className = "card";
  el.draggable = true;
  el.dataset.cardId = card.id;
  el.setAttribute("data-card-id", card.id);

  const title = document.createElement("div");
  title.className = "card-title";
  title.textContent = card.title || "(untitled)";
  el.appendChild(title);

  const meta = document.createElement("div");
  meta.className = "card-meta";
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
  if (card.agent_slug || card.agent_id || card.pinned_agent_id) {
    const badge = document.createElement("span");
    badge.className = "badge agent-model-badge";
    const slug =
      card.agent_slug ||
      (card.pinned_agent_id ? "pinned agent" : card.agent_id);
    const modelLabel = card.agent_model_id
      ? formatProviderModel(card.agent_provider_id, card.agent_model_id, card.agent_variant)
      : "default model";
    badge.textContent = slug + " · " + modelLabel;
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
  el.appendChild(meta);

  if (card.description) {
    const desc = document.createElement("p");
    desc.textContent = card.description;
    el.appendChild(desc);
  }

  el.addEventListener("dragstart", (event) => {
    draggedCardId = card.id;
    if (event.dataTransfer) {
      event.dataTransfer.setData("text/plain", card.id);
      event.dataTransfer.effectAllowed = "move";
    }
  });
  el.addEventListener("dragend", () => { draggedCardId = null; });
  el.addEventListener("click", () => openDrawer(card));
  return el;
}

// ---------------------------------------------------------------- card drawer

function cardKindOf(card) {
  if (!currentBoard || !card) return null;
  const lists = boardLists(currentBoard);
  const found = lists.find((l) => l.id === card.list_id);
  return found ? (found.kind || null) : null;
}

async function loadAgentsForDrawer(card) {
  const select = $("drawer-pinned-agent");
  select.innerHTML = "";
  const empty = document.createElement("option");
  empty.value = "";
  empty.textContent = "(no pinned agent)";
  select.appendChild(empty);
  let agents = [];
  if (!currentProjectId) return agents;
  try {
    const data = await fetchJson(`/api/projects/${currentProjectId}/agents`);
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
  currentCard = card;
  currentCardKind = cardKindOf(card);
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
  const assignedAgent =
    (drawerAgents || []).find((a) => a.id === card.agent_id) || null;
  const pinnedAgent =
    (drawerAgents || []).find((a) => a.id === card.pinned_agent_id) || null;
  const agentForMeta = assignedAgent || pinnedAgent;
  const slug =
    card.agent_slug ||
    (agentForMeta && (agentForMeta.slug || agentForMeta.name)) ||
    null;
  const provider =
    card.agent_provider_id ||
    (agentForMeta && agentForMeta.provider_id) ||
    null;
  const modelText = card.agent_model_id
    ? formatProviderModel(card.agent_provider_id, card.agent_model_id, card.agent_variant)
    : agentForMeta && agentForMeta.model_id
      ? formatProviderModel(agentForMeta.provider_id, agentForMeta.model_id, agentForMeta.variant)
      : "default model";
  const hasAgent = !!(slug || card.agent_id || card.pinned_agent_id || provider || card.agent_model_id);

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
  await loadComments(card);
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
  stopSessionViewerAutoRefresh();
  closeSessionViewer();
  $("card-drawer").hidden = true;
  currentCard = null;
  currentCardKind = null;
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

function markdownLite(text, options) {
  const opts = options || {};
  // Always escape HTML first; every transform below works on the escaped
  // text, so user-authored markup can never become live HTML.
  let html = escapeHtml(text == null ? "" : text);
  const codeBlocks = [];
  html = html.replace(/```[^\n]*\n?([\s\S]*?)```/g, (match, code) => {
    codeBlocks.push(code);
    return "\u0000" + (codeBlocks.length - 1) + "\u0000";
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
  html = html.replace(/`([^`\n]+)`/g, "<code>$1</code>");
  html = html.replace(/\u0000(\d+)\u0000/g, (match, idx) => '<pre class="sv-code">' + codeBlocks[Number(idx)] + "</pre>");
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

function sessionToolHtml(part) {
  const state = (part && typeof part.state === "object" && part.state) || {};
  const status = String(state.status || part.status || "").trim();
  const statusLower = status.toLowerCase();
  const icons = { completed: "✓", error: "✗", running: "▶", streaming: "…", pending: "…" };
  const icon = icons[statusLower] || (statusLower ? "…" : "");
  const toolName = part.name || part.tool || "tool";
  const metadata = (state.metadata && typeof state.metadata === "object") ? state.metadata : {};
  const title = metadata.title || part.title || "";
  const toolClass = "sv-tool" +
    (statusLower === "error" ? " sv-tool-error" : "") +
    (statusLower ? " sv-tool-" + statusLower.replace(/[^a-z0-9-]/g, "") : "");
  let html = '<div class="' + escapeHtml(toolClass) + '" data-status="' + escapeHtml(status) + '">';
  html += '<div class="sv-tool-header"><span class="sv-tool-status">' +
    escapeHtml(icon + (status ? " " + status : "")) +
    '</span> <strong>' + escapeHtml(toolName) + "</strong>";
  if (title) html += ' <span>' + escapeHtml(title) + "</span>";
  html += "</div>";
  html += '<div class="sv-tool-body">';
  const input = state.input !== undefined ? state.input : part.input;
  if (input !== undefined) {
    let inputText = "";
    try { inputText = JSON.stringify(input, null, 2); } catch (e) { inputText = String(input); }
    html += '<details class="sv-tool-input"><summary>Input</summary><pre>' + escapeHtml(inputText) + "</pre></details>";
  }
  const outputText = sessionToolOutputText(state);
  if (outputText) {
    html += "<details" + (statusLower === "error" ? " open" : "") + "><summary>Output</summary><pre>" +
      escapeHtml(outputText) + "</pre></details>";
  }
  if (state.error) {
    const errorText = typeof state.error === "string" ? state.error : (() => { try { return JSON.stringify(state.error, null, 2); } catch (e) { return String(state.error); } })();
    html += '<pre class="sv-tool-error-text">' + escapeHtml(errorText) + "</pre>";
  } else if (statusLower === "error" && outputText) {
    html += '<pre class="sv-tool-error-text">' + escapeHtml(outputText) + "</pre>";
  }
  html += "</div></div>";
  return html;
}

function renderSessionTranscript(messages, container, card) {
  let el = null;
  if (typeof container === "string") el = $(container);
  else if (container) el = container;
  if (!el) el = $("session-viewer-body") || $("session-viewer");
  if (!el) return;
  const effectiveCard = card || currentCard;
  const list = Array.isArray(messages) ? messages : asArray(messages, ["messages", "data"]);
  if (!list || list.length === 0) {
    el.innerHTML = '<p class="sv-empty">No messages yet.</p>';
    fadeInNewChatMessages(el, ".sv-user, .sv-assistant, .sv-system");
    return;
  }
  let html = "";
  for (const msg of list) {
    if (!msg) continue;
    const kind = String(msg.type || msg.role || "").toLowerCase();
    if (kind === "user") {
      const text = sessionTextOf(msg);
      html += '<div class="sv-user' + msgEnter("s:" + msg.id) + '"><div class="sv-user-bubble"><div class="sv-text">' +
        markdownLite(text) + "</div>";
      const files = Array.isArray(msg.files) ? msg.files : (Array.isArray(msg.attachments) ? msg.attachments : []);
      if (files.length > 0) {
        const names = files.map((f) => {
          if (typeof f === "string") return f;
          return f.name || f.filename || f.path || f.id || (() => { try { return JSON.stringify(f); } catch (e) { return String(f); } })();
        }).join(", ");
        html += '<div class="sv-user-files">' + escapeHtml("Files: " + names) + "</div>";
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
          if (partType === "text") {
            html += '<div class="sv-text">' + markdownLite(part.text || part.content || "") + "</div>";
          } else if (partType === "reasoning") {
            html += '<details class="sv-reasoning"><summary>Reasoning</summary><pre>' +
              escapeHtml(part.text || part.content || "") + "</pre></details>";
          } else if (partType === "tool") {
            html += sessionToolHtml(part);
          } else {
            let raw = "";
            try { raw = JSON.stringify(part, null, 2); } catch (e) { raw = String(part); }
            html += '<pre class="sv-unknown">' + escapeHtml(raw) + "</pre>";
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
  el.innerHTML = html;
  fadeInNewChatMessages(el, ".sv-user, .sv-assistant, .sv-system");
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
    box.className = "permission-request session-permission";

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

async function loadSessionMessages(cardId) {
  const id = cardId || lastSessionCardId || (currentCard && currentCard.id);
  if (!id) return;
  lastSessionCardId = id;
  const viewer = $("session-viewer");
  if (viewer) viewer.hidden = false;
  const cardForHeader = (currentCard && String(currentCard.id) === String(id)) ? currentCard : null;
  const sessionIdEl = $("session-viewer-session-id");
  if (sessionIdEl) {
    sessionIdEl.textContent = cardForHeader && cardForHeader.session_id ? String(cardForHeader.session_id) : "";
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
  try {
    const data = await fetchJson(`/api/cards/${id}/messages`);
    const messages = Array.isArray(data) ? data : asArray(data, ["messages", "data"]);
    renderSessionTranscript(messages, bodyEl, cardForHeader || currentCard);
    if (bodyEl) bodyEl.scrollTop = bodyEl.scrollHeight;
  } catch (e) {
    if (bodyEl) {
      bodyEl.innerHTML = '<div class="sv-error">' +
        escapeHtml("Failed to load session messages: " + e.message) + "</div>";
    }
    setMessage("Failed to load session messages: " + e.message);
  }
  let sessionPermissions = [];
  try {
    const permissionData = await fetchJson(`/api/cards/${id}/session-permissions`);
    sessionPermissions = Array.isArray(permissionData)
      ? permissionData
      : asArray(permissionData, ["permissions", "data"]);
  } catch (e) {
    sessionPermissions = [];
  }
  renderSessionPermissions(sessionPermissions, id);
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
  const builtins = (data && Array.isArray(data.builtins)) ? data.builtins : asArray(data, ["builtins"]);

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

  actions.append(enabledLabel, toggleBtn, deleteBtn);
  box.appendChild(actions);
  return box;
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

async function loadPermissions() {
  const listEl = $("permissions-list");
  if (!listEl) return;
  let data;
  try {
    data = await fetchJson("/api/opencode/permissions");
  } catch (e) {
    listEl.textContent = "Failed to load permissions: " + e.message;
    return;
  }
  const permissions = asArray(data, ["permissions", "requests"]);
  listEl.innerHTML = "";
  if (permissions.length === 0) {
    const empty = document.createElement("p");
    empty.textContent = "No pending permissions.";
    listEl.appendChild(empty);
    return;
  }
  for (const perm of permissions) {
    listEl.appendChild(renderPermission(perm));
  }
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
    return;
  }
  const questions = asArray(data, ["questions", "forms"]);
  listEl.innerHTML = "";
  if (questions.length === 0) {
    const empty = document.createElement("p");
    empty.textContent = "No pending agent questions.";
    listEl.appendChild(empty);
    return;
  }
  for (const question of questions) {
    listEl.appendChild(renderQuestion(question));
  }
}

function renderQuestion(question) {
  const box = document.createElement("div");
  box.className = "agent-question question-request";
  const sessionID = question.sessionID || question.sessionId || question.session_id || "";
  const requestId = question.id || question.requestID || question.requestId || "";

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

  const detail = document.createElement("pre");
  detail.className = "output";
  detail.textContent = JSON.stringify(question, null, 2);
  box.appendChild(detail);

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
      if (currentProjectId) await loadBoard(currentProjectId);
    } catch (e) {
      setMessage("Coordinator tick failed: " + e.message);
    }
  });

  const coordinatorChatForm = $("coordinator-chat-form");
  if (coordinatorChatForm) {
    coordinatorChatForm.addEventListener("submit", async (event) => {
      event.preventDefault();
      if (!currentProjectId) {
        setMessage("Select a project first.");
        return;
      }
      const input = $("coordinator-chat-input");
      const sendBtn = $("coordinator-chat-send-btn");
      const message = input ? input.value.trim() : "";
      if (!message) return;
      if (sendBtn) sendBtn.disabled = true;
      if (input) input.disabled = true;
      try {
        const data = await fetchJson(
          `/api/projects/${currentProjectId}/coordinator-chat`,
          jsonOptions("POST", { message })
        );
        const listEl = $("coordinator-chat-messages");
        if (listEl) {
          if (!listEl.querySelector(".coordinator-chat-message")) listEl.innerHTML = "";
          listEl.appendChild(renderCoordinatorChatMessage({
            role: "user",
            author_name: currentUser ? currentUser.name : "",
            body: message,
          }));
          listEl.appendChild(renderCoordinatorChatMessage({
            role: "coordinator",
            author_name: "Coordinator",
            body: data.reply || "",
            actions: data.actions_applied || [],
          }));
          fadeInNewChatMessages(listEl, ".coordinator-chat-message");
          listEl.scrollTop = listEl.scrollHeight;
        }
        if (input) input.value = "";
        await loadBoard(currentProjectId);
        await loadCoordinatorStatus();
      } catch (e) {
        setMessage("Coordinator Chat failed: " + e.message);
        await loadCoordinatorChat(currentProjectId).catch(() => {});
      } finally {
        if (sendBtn) sendBtn.disabled = false;
        if (input) {
          input.disabled = false;
          input.focus();
        }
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
      if (!currentProjectId) {
        setMessage("Select a project first.");
        return;
      }
      const providerEl = $("chat-provider-select");
      const modelEl = $("chat-model-select");
      const variantEl = $("chat-variant-input");
      const providerId = providerEl ? providerEl.value.trim() : "";
      const modelId = modelEl ? modelEl.value.trim() : "";
      const variant = variantEl ? variantEl.value.trim() : "";
      try {
        const settings = await fetchJson(
          `/api/projects/${currentProjectId}/coordinator-chat/settings`,
          jsonOptions("PUT", {
            provider_id: providerId || null,
            model_id: modelId || null,
            variant: variant || null,
          })
        );
        if (settings && typeof settings === "object") {
          populateChatProviderSelect(settings.provider_id || "");
          populateChatModelSelect(settings.provider_id || "", settings.model_id || "");
          if (variantEl) variantEl.value = settings.variant || "";
        }
        setMessage("Coordinator Chat model saved.");
      } catch (e) {
        setMessage("Failed to save Coordinator Chat model: " + e.message);
      }
    });
  }

  $("refresh-permissions-btn").addEventListener("click", loadPermissions);
  $("refresh-questions-btn").addEventListener("click", loadQuestions);

  $("toggle-agents-btn").addEventListener("click", () => {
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

  $("create-agent-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!currentProjectId) {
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
    try {
      await fetchJson(`/api/projects/${currentProjectId}/agents`, jsonOptions("POST", payload));
      event.target.reset();
      $("agent-max-concurrent").value = "3";
      updateAgentModelPreview();
      await loadAgents(currentProjectId);
    } catch (e) {
      setMessage("Failed to create agent: " + e.message);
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
    if (!currentCard) return;
    const id = currentCard.id;
    try {
      await fetchJson(`/api/cards/${id}`, jsonOptions("PATCH", {
        title: $("drawer-title").value.trim(),
        description: $("drawer-description").value,
        priority: $("drawer-priority").value,
        labels: parseCommaList($("drawer-labels").value),
        pinned_agent_id: $("drawer-pinned-agent").value || null,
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

  $("drawer-approve-btn").addEventListener("click", () => {
    if (!currentCard) return;
    drawerAction(`/api/cards/${currentCard.id}/approve`, { method: "POST" });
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

  const viewSessionBtn = $("drawer-view-session-btn");
  if (viewSessionBtn) {
    viewSessionBtn.textContent = "Jump into session";
    viewSessionBtn.addEventListener("click", async () => {
      if (!currentCard) return;
      const viewer = $("session-viewer");
      if (viewer) viewer.hidden = false;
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

  const sessionCloseBtn = $("session-viewer-close-btn");
  if (sessionCloseBtn) {
    sessionCloseBtn.addEventListener("click", () => {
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

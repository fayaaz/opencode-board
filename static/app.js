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
    if (
      isAllProjectsView ||
      !currentProjectId ||
      !projectId ||
      String(projectId) === String(currentProjectId)
    ) {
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
  body.textContent = message.body || "";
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

function renderBoard(data) {
  const columnsEl = $("board-columns");
  columnsEl.innerHTML = "";
  const lists = boardLists(data);
  const filtersActive = hasActiveBoardFilters();
  let totalCount = 0;
  let visibleCount = 0;
  for (const list of lists) {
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
    const allCards = Array.isArray(list.cards) ? list.cards : asArray(list, ["cards"]);
    totalCount += allCards.length;
    // Client-side filtering: only matching cards are rendered, but the
    // underlying board data (and its ordering) is left untouched.
    const cards = filtersActive ? filterBoardCards(allCards) : allCards;
    visibleCount += cards.length;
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

function renderCard(card, options) {
  const opts = options || {};
  const showProject = opts.showProject || isAllProjectsView || !!card.project_name;
  const el = document.createElement("article");
  el.className = "card" + (isAllProjectsView ? " all-projects-card" : "");
  // Dragging is disabled in the All-projects view (moves across projects
  // are refused there; see the column drop handler). In a single project
  // cards stay draggable even when filtered: the dragstart handler below
  // announces/clears filters before the drag is applied, so the first
  // effect of starting a drag on a filtered board is clearing the filters.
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
  if (card.warning) {
    const badge = document.createElement("span");
    badge.className = "badge warning";
    badge.textContent = card.warning;
    badge.title = card.warning;
    meta.appendChild(badge);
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
  currentCard = card;
  currentCardKind = cardKindOf(card);
  $("drawer-title").value = card.title || "";
  $("drawer-description").value = card.description || "";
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

function markdownLite(text) {
  let html = escapeHtml(text == null ? "" : text);
  const codeBlocks = [];
  html = html.replace(/```[^\n]*\n?([\s\S]*?)```/g, (match, code) => {
    codeBlocks.push(code);
    return "\u0000" + (codeBlocks.length - 1) + "\u0000";
  });
  html = html.replace(/^#{1,6}\s+([^\n]+)$/gm, "<h4>$1</h4>");
  html = html.replace(/^\s*[-*]\s+([^\n]+)$/gm, "• $1");
  html = html.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  html = html.replace(/`([^`\n]+)`/g, "<code>$1</code>");
  html = html.replace(/\u0000(\d+)\u0000/g, (match, idx) => '<pre class="sv-code">' + codeBlocks[Number(idx)] + "</pre>");
  return html;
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
    return;
  }
  let html = "";
  for (const msg of list) {
    if (!msg) continue;
    const kind = String(msg.type || msg.role || "").toLowerCase();
    if (kind === "user") {
      const text = sessionTextOf(msg);
      html += '<div class="sv-user"><div class="sv-user-bubble"><div class="sv-text">' +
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
      html += '<div class="sv-assistant">';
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
      html += '<div class="sv-system">' + escapeHtml(label) +
        (otherText ? " — " + escapeHtml(otherText) : "") + "</div>";
    }
  }
  el.innerHTML = html;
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
  // Remember this project's agents so the assigned-agent board filter can
  // offer them even for cards that are not currently on screen.
  agentsByProjectId[String(pid)] = agents;
  refreshBoardFilterControls();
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

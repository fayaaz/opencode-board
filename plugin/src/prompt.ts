// Prompt parsing and the per-session board credential cache.
//
// A board-dispatched session receives one prompt containing a fenced
// ```board-context JSON block ({"token": …, "url": …, …}) alongside the
// `BOARD_TOKEN=<64-hex> BOARD_URL=<url>` pair the `board` CLI is invoked
// with. The JSON block is preferred; the prefix remains the fallback for
// older in-flight sessions. The prompt hook records the pair in memory,
// keyed by sessionID; follow-up prompts from the board carry a rotated
// token and replace the entry. Nothing is persisted and the token is
// never logged: it exists only in this in-memory map and in
// Authorization headers.

export interface BoardCredentials {
  token: string;
  url: string;
}

/** Normalize a board base URL: trim trailing whitespace/punctuation noise and trailing slashes. */
export function normalizeBoardUrl(raw: string): string | undefined {
  const trimmed = raw.trim().replace(/\\?["'`)\].,;]+$/, "").replace(/\/+$/, "");
  if (!trimmed) return undefined;
  try {
    const url = new URL(trimmed);
    if (url.protocol !== "http:" && url.protocol !== "https:") return undefined;
    return url.origin + url.pathname.replace(/\/+$/, "");
  } catch {
    return undefined;
  }
}

const HEX_64 = /^[0-9a-fA-F]{64}$/;

/** Validate a parsed board-context payload into credentials, if usable. */
function credentialsFromContext(value: unknown, fallbackUrl?: string): BoardCredentials | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const record = value as Record<string, unknown>;
  const token = typeof record.token === "string" && HEX_64.test(record.token) ? record.token : undefined;
  if (!token) return undefined;
  const url =
    (typeof record.url === "string" ? normalizeBoardUrl(record.url) : undefined) ??
    (fallbackUrl ? normalizeBoardUrl(fallbackUrl) : undefined);
  if (!url) return undefined;
  return { token, url };
}

/**
 * Extract credentials from the last valid fenced ```board-context JSON
 * block in the text. Tolerates the JSON-escaped form produced when a
 * message is serialized (`\n`, `\"`) on the recent-message scan path.
 * Returns undefined when no block parses to a valid token/url pair.
 */
function parseBoardContextBlock(text: string, fallbackUrl?: string): BoardCredentials | undefined {
  const blockPattern = /```board-context[^\S\r\n]*(?:\r?\n|\\r\\n|\\n)?([\s\S]*?)```/g;
  let found: BoardCredentials | undefined;
  for (const match of text.matchAll(blockPattern)) {
    const raw = match[1].trim();
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch {
      try {
        parsed = JSON.parse(raw.replace(/\\"/g, '"').replace(/\\n/g, "\n").replace(/\\r/g, "\r"));
      } catch {
        continue;
      }
    }
    found = credentialsFromContext(parsed, fallbackUrl) ?? found;
  }
  return found;
}

/**
 * Extract board credentials from prompt text, preferring the fenced
 * board-context JSON block (last valid block wins, so rotation works).
 * Falls back to the latest `BOARD_TOKEN=… BOARD_URL=…` pair for prompts
 * from older board versions; the plugin `url` option is only a fallback
 * when the text has no URL.
 */
export function parseBoardCredentials(text: string, fallbackUrl?: string): BoardCredentials | undefined {
  if (!text) return undefined;
  const fromContext = parseBoardContextBlock(text, fallbackUrl);
  if (fromContext) return fromContext;
  // Fresh global regexes per call: sharing them would leak lastIndex
  // between scans and silently miss credentials in later messages.
  const tokenPattern = /BOARD_TOKEN=([0-9a-fA-F]{64})(?![0-9a-fA-F])/g;
  // Stop the URL at whitespace or JSON/string delimiters so serialized
  // messages (`...BOARD_URL=http://host:8787"}`) still parse cleanly.
  const urlPattern = /BOARD_URL=(https?:\/\/[^\s"'\\\]\)]+)/g;
  let token: string | undefined;
  for (const match of text.matchAll(tokenPattern)) token = match[1];
  if (!token) return undefined;

  let url: string | undefined;
  for (const match of text.matchAll(urlPattern)) url = normalizeBoardUrl(match[1]) ?? url;
  url ??= fallbackUrl ? normalizeBoardUrl(fallbackUrl) : undefined;
  if (!url) return undefined;
  return { token, url };
}

/** How many recent messages to scan on a cache miss (plugin reload, fork, …). */
const RECENT_MESSAGE_LIMIT = 25;

/**
 * Find the latest credentials in a session's recent messages, tolerating
 * the varied V2 message shapes (user `text`, content parts, nested parts).
 * Serializing each message and scanning the text covers every shape the
 * dispatch prompt can appear in without coupling to one schema version.
 */
export function extractCredentialsFromMessages(
  messages: readonly unknown[],
  fallbackUrl?: string,
): BoardCredentials | undefined {
  const recent = messages.slice(-RECENT_MESSAGE_LIMIT);
  for (let i = recent.length - 1; i >= 0; i--) {
    const message = recent[i];
    const text =
      typeof message === "string"
        ? message
        : (() => {
            try {
              return JSON.stringify(message) ?? "";
            } catch {
              return "";
            }
          })();
    const found = parseBoardCredentials(text, fallbackUrl);
    if (found) return found;
  }
  return undefined;
}

export type WorkflowContextKind = "workflow-command" | "host-operation";

/**
 * Per-run host workflow command context delivered in a fenced
 * ```board-workflow JSON block. Unlike the per-card dispatch token this
 * credential is one-time and scoped to a single command run's callback.
 * Host-operation blocks carry `kind: "host-operation"`, an `operation`
 * name and fixed `args` instead of a shell command/cwd.
 */
export interface WorkflowContext {
  kind: WorkflowContextKind;
  run_id: string;
  token: string;
  url: string;
  callback_url: string;
  command: string;
  cwd: string;
  env: Record<string, string>;
  timeout_seconds: number;
  card_id?: string;
  project_id?: string;
  operation?: string;
  args?: Record<string, unknown>;
}

function workflowContextFromValue(value: unknown, fallbackUrl?: string): WorkflowContext | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const record = value as Record<string, unknown>;
  const runId = typeof record.run_id === "string" ? record.run_id.trim() : "";
  const token = typeof record.token === "string" && HEX_64.test(record.token) ? record.token : undefined;
  const rawKind = typeof record.kind === "string" ? record.kind : "workflow-command";
  if (rawKind !== "workflow-command" && rawKind !== "host-operation") return undefined;
  const kind = rawKind as WorkflowContextKind;
  if (!runId || !token) return undefined;
  let operation: string | undefined;
  let args: Record<string, unknown> | undefined;
  if (kind === "host-operation") {
    operation = typeof record.operation === "string" ? record.operation.trim() : "";
    if (!operation) return undefined;
    args =
      typeof record.args === "object" && record.args !== null && !Array.isArray(record.args)
        ? (record.args as Record<string, unknown>)
        : {};
  }
  const command = typeof record.command === "string" ? record.command : "";
  const cwd = typeof record.cwd === "string" ? record.cwd : "";
  if (kind === "workflow-command" && (!command || !cwd)) return undefined;
  const url =
    (typeof record.url === "string" ? normalizeBoardUrl(record.url) : undefined) ??
    (fallbackUrl ? normalizeBoardUrl(fallbackUrl) : undefined) ??
    "http://127.0.0.1:8787";
  const callbackUrl =
    (typeof record.callback_url === "string" ? record.callback_url : undefined) ??
    `${url}/api/workflow-commands/${encodeURIComponent(runId)}/complete`;
  const env: Record<string, string> = {};
  if (typeof record.env === "object" && record.env !== null) {
    for (const [key, raw] of Object.entries(record.env as Record<string, unknown>)) {
      if (typeof raw === "string") env[key] = raw;
    }
  }
  const timeout = typeof record.timeout_seconds === "number" && Number.isFinite(record.timeout_seconds) && record.timeout_seconds > 0
    ? record.timeout_seconds
    : 300;
  const context: WorkflowContext = {
    kind,
    run_id: runId,
    token,
    url,
    callback_url: callbackUrl,
    command,
    cwd,
    env,
    timeout_seconds: timeout,
    card_id: typeof record.card_id === "string" ? record.card_id : undefined,
    project_id: typeof record.project_id === "string" ? record.project_id : undefined,
  };
  if (kind === "host-operation") {
    context.operation = operation;
    context.args = args ?? {};
  }
  return context;
}

/**
 * Parse the last valid fenced ```<blockName> JSON block in `text` with
 * `fromValue`. Prompts may carry the block JSON-escaped on a single line, so a
 * failed parse is retried after unescaping.
 */
function parseFencedContextBlock<T>(
  text: string,
  blockName: string,
  fromValue: (value: unknown, fallbackUrl?: string) => T | undefined,
  fallbackUrl?: string,
): T | undefined {
  const blockPattern = new RegExp(
    `\`\`\`${blockName}[^\\S\\r\\n]*(?:\\r?\\n|\\\\r\\\\n|\\\\n)?([\\s\\S]*?)\`\`\``,
    "g",
  );
  let found: T | undefined;
  for (const match of text.matchAll(blockPattern)) {
    const raw = match[1].trim();
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch {
      try {
        parsed = JSON.parse(raw.replace(/\\"/g, '"').replace(/\\n/g, "\n").replace(/\\r/g, "\r"));
      } catch {
        continue;
      }
    }
    found = fromValue(parsed, fallbackUrl) ?? found;
  }
  return found;
}

/** Scan recent messages newest-first and return the first parsed context. */
function extractContextFromMessages<T>(
  messages: readonly unknown[],
  parse: (text: string) => T | undefined,
): T | undefined {
  const recent = messages.slice(-RECENT_MESSAGE_LIMIT);
  for (let i = recent.length - 1; i >= 0; i--) {
    const message = recent[i];
    const text =
      typeof message === "string"
        ? message
        : (() => {
            try {
              return JSON.stringify(message) ?? "";
            } catch {
              return "";
            }
          })();
    const found = parse(text);
    if (found) return found;
  }
  return undefined;
}

function parseWorkflowContextBlock(text: string, fallbackUrl?: string): WorkflowContext | undefined {
  return parseFencedContextBlock(text, "board-workflow", workflowContextFromValue, fallbackUrl);
}

export function parseWorkflowContext(text: string, fallbackUrl?: string): WorkflowContext | undefined {
  if (!text) return undefined;
  return parseWorkflowContextBlock(text, fallbackUrl);
}

export function extractWorkflowContextFromMessages(
  messages: readonly unknown[],
  fallbackUrl?: string,
): WorkflowContext | undefined {
  return extractContextFromMessages(messages, (text) => parseWorkflowContext(text, fallbackUrl));
}

/** In-memory cache of the latest parsed context per session. */
export class SessionContextCache<T> {
  readonly #bySession = new Map<string, T>();
  readonly #parse: (text: string, fallbackUrl?: string) => T | undefined;

  constructor(parse: (text: string, fallbackUrl?: string) => T | undefined) {
    this.#parse = parse;
  }

  get(sessionID: string): T | undefined {
    return this.#bySession.get(sessionID);
  }

  set(sessionID: string, context: T): void {
    this.#bySession.set(sessionID, context);
  }

  clear(sessionID: string): void {
    this.#bySession.delete(sessionID);
  }

  observePrompt(sessionID: string, text: string, fallbackUrl?: string): T | undefined {
    const found = this.#parse(text, fallbackUrl);
    if (found) this.#bySession.set(sessionID, found);
    return found;
  }

  observeMessages(sessionID: string, messages: readonly unknown[], fallbackUrl?: string): T | undefined {
    const found = extractContextFromMessages(messages, (text) => this.#parse(text, fallbackUrl));
    if (found) this.#bySession.set(sessionID, found);
    return found;
  }
}

/** In-memory cache of the latest workflow command context per session. */
export class SessionWorkflowContextCache extends SessionContextCache<WorkflowContext> {
  constructor() {
    super(parseWorkflowContext);
  }
}

/**
 * Per-run host operation context delivered in a fenced
 * ```board-host-operation JSON block. The one-time token authorizes only the
 * structured callback for this single run; the plugin executes the operation
 * host-side and reports the result.
 */
export interface HostOperationContext {
  run_id: string;
  token: string;
  url: string;
  callback_url: string;
  operation: string;
  params: Record<string, unknown>;
  timeout_seconds: number;
  card_id?: string;
  project_id?: string;
}

function hostOperationContextFromValue(value: unknown, fallbackUrl?: string): HostOperationContext | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const record = value as Record<string, unknown>;
  const runId = typeof record.run_id === "string" ? record.run_id.trim() : "";
  const token = typeof record.token === "string" && HEX_64.test(record.token) ? record.token : undefined;
  const operation = typeof record.operation === "string" ? record.operation.trim() : "";
  if (!runId || !token || !operation) return undefined;
  const url =
    (typeof record.url === "string" ? normalizeBoardUrl(record.url) : undefined) ??
    (fallbackUrl ? normalizeBoardUrl(fallbackUrl) : undefined) ??
    "http://127.0.0.1:8787";
  const callbackUrl =
    (typeof record.callback_url === "string" ? record.callback_url : undefined) ??
    `${url}/api/host-operations/${encodeURIComponent(runId)}/complete`;
  const params =
    typeof record.params === "object" && record.params !== null && !Array.isArray(record.params)
      ? (record.params as Record<string, unknown>)
      : {};
  const timeout =
    typeof record.timeout_seconds === "number" &&
    Number.isFinite(record.timeout_seconds) &&
    record.timeout_seconds > 0
      ? record.timeout_seconds
      : 300;
  return {
    run_id: runId,
    token,
    url,
    callback_url: callbackUrl,
    operation,
    params,
    timeout_seconds: timeout,
    card_id: typeof record.card_id === "string" ? record.card_id : undefined,
    project_id: typeof record.project_id === "string" ? record.project_id : undefined,
  };
}

export function parseHostOperationContext(
  text: string,
  fallbackUrl?: string,
): HostOperationContext | undefined {
  if (!text) return undefined;
  return parseFencedContextBlock(text, "board-host-operation", hostOperationContextFromValue, fallbackUrl);
}

export function extractHostOperationContextFromMessages(
  messages: readonly unknown[],
  fallbackUrl?: string,
): HostOperationContext | undefined {
  return extractContextFromMessages(messages, (text) => parseHostOperationContext(text, fallbackUrl));
}

/** In-memory cache of the latest host operation context per session. */
export class SessionHostOperationContextCache extends SessionContextCache<HostOperationContext> {
  constructor() {
    super(parseHostOperationContext);
  }
}

export class SessionCredentialCache {
  readonly #bySession = new Map<string, BoardCredentials>();

  get(sessionID: string): BoardCredentials | undefined {
    return this.#bySession.get(sessionID);
  }

  set(sessionID: string, credentials: BoardCredentials): void {
    this.#bySession.set(sessionID, credentials);
  }

  clear(sessionID: string): void {
    this.#bySession.delete(sessionID);
  }

  /** Record credentials from an admitted prompt; returns them when found. */
  observePrompt(sessionID: string, text: string, fallbackUrl?: string): BoardCredentials | undefined {
    const found = parseBoardCredentials(text, fallbackUrl);
    if (found) this.#bySession.set(sessionID, found);
    return found;
  }

  /** Record credentials scanned from recent messages (cache-miss path). */
  observeMessages(sessionID: string, messages: readonly unknown[], fallbackUrl?: string): BoardCredentials | undefined {
    const found = extractCredentialsFromMessages(messages, fallbackUrl);
    if (found) this.#bySession.set(sessionID, found);
    return found;
  }
}

/** The slice of the V2 prompt-hook event this plugin reads. */
export interface SessionPromptEventLike {
  sessionID: string;
  prompt: { text: string };
}

/**
 * Build the `ctx.session.hook("prompt", …)` callback: every admitted
 * prompt is scanned for a (possibly rotated) board credential pair.
 */
export function createPromptHook(
  cache: SessionCredentialCache,
  fallbackUrl?: string,
  workflowCache?: SessionWorkflowContextCache,
  hostOperationCache?: SessionHostOperationContextCache,
): (event: SessionPromptEventLike) => void {
  return (event) => {
    const text = event.prompt?.text ?? "";
    cache.observePrompt(String(event.sessionID), text, fallbackUrl);
    workflowCache?.observePrompt(String(event.sessionID), text, fallbackUrl);
    hostOperationCache?.observePrompt(String(event.sessionID), text, fallbackUrl);
  };
}

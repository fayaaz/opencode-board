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
): (event: SessionPromptEventLike) => void {
  return (event) => {
    cache.observePrompt(String(event.sessionID), event.prompt?.text ?? "", fallbackUrl);
  };
}

// Thin HTTP client for the OpenCode Board REST API.
//
// This mirrors the `board` CLI (`tools/board`) exactly: same routes, same
// payloads, same list-kind normalization, same project resolution. The
// per-card Bearer token is the only credential; it is sent as an
// Authorization header and never logged, stored, or included in errors
// (server error text is redacted before it can reach a tool result).
import { normalizeBoardUrl, type SessionCredentialCache } from "./prompt.ts";

export class BoardError extends Error {
  readonly status?: number;

  constructor(message: string, status?: number) {
    super(message);
    this.name = "BoardError";
    this.status = status;
  }
}

/** The cached token was rejected (expired/revoked/rotated away). */
export class BoardAuthError extends BoardError {
  constructor(message = "board token expired or revoked (HTTP 401)") {
    super(message, 401);
    this.name = "BoardAuthError";
  }
}

/** Remove every occurrence of `token` from text destined for logs or tool output. */
export function redactToken(text: string, token?: string): string {
  if (!token) return text;
  return text.split(token).join("[redacted]");
}

/**
 * Match the CLI's `normalize_kind` (`tools/board`): a UUID list id passes
 * through untouched, otherwise lowercase, hyphens/spaces become `_`, and
 * `inprogress` collapses to `in_progress`.
 */
export function normalizeListKind(raw: string): string {
  const text = String(raw ?? "").trim();
  if (/^[0-9a-fA-F-]{36}$/.test(text) && [...text].every((c) => /[0-9a-fA-F-]/.test(c))) return text;
  const joined = text
    .toLowerCase()
    .replaceAll("-", "_")
    .split(/\s+/)
    .filter(Boolean)
    .join("_");
  if (joined === "inprogress" || joined === "in_progress") return "in_progress";
  return joined;
}

/** Same ceiling and allowlist as the server (`src/lib.rs`) and `board` CLI. */
export const MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024;
export const IMAGE_CONTENT_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"] as const;

const IMAGE_CONTENT_TYPE_BY_EXTENSION: Record<string, string> = {
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".gif": "image/gif",
  ".webp": "image/webp",
};

/** Map an image file extension to the content type the CLI would declare. */
export function imageContentTypeForPath(path: string): string | undefined {
  const lower = String(path ?? "").toLowerCase();
  const dot = lower.lastIndexOf(".");
  return dot >= 0 ? IMAGE_CONTENT_TYPE_BY_EXTENSION[lower.slice(dot)] : undefined;
}

/** Identify an image by magic bytes, matching the server's sniffing. */
export function sniffImageContentType(data: Uint8Array): string | undefined {
  const starts = (...prefix: number[]) => prefix.every((byte, index) => data[index] === byte);
  if (starts(0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a)) return "image/png";
  if (starts(0xff, 0xd8, 0xff)) return "image/jpeg";
  if (starts(0x47, 0x49, 0x46, 0x38, 0x37, 0x61) || starts(0x47, 0x49, 0x46, 0x38, 0x39, 0x61)) {
    return "image/gif";
  }
  if (data.length >= 12 && starts(0x52, 0x49, 0x46, 0x46) && data[8] === 0x57 && data[9] === 0x45 && data[10] === 0x42 && data[11] === 0x50) {
    return "image/webp";
  }
  return undefined;
}

/** Base64 for a JSON upload payload, without relying on Node-specific globals. */
export function encodeBase64(data: Uint8Array): string {
  let binary = "";
  const chunkSize = 0x8000;
  for (let offset = 0; offset < data.length; offset += chunkSize) {
    binary += String.fromCharCode(...data.subarray(offset, offset + chunkSize));
  }
  return btoa(binary);
}

const DEFAULT_WAIT_TIMEOUT_SECONDS = 600;
export const MAX_WAIT_TIMEOUT_SECONDS = 3600;
const DEFAULT_WAIT_INTERVAL_SECONDS = 1;
const MIN_WAIT_INTERVAL_SECONDS = 0.05;

export type WaitOutcome = "review" | "done" | "blocked" | "timeout";

export interface WaitForCardOptions {
  /** Bounded by default (600 s) and capped at 3600 s; 0 polls once then times out. */
  timeoutSeconds?: number;
  /** Default 1 s; floors at 0.05 s so a caller cannot spin. */
  intervalSeconds?: number;
  signal?: AbortSignal;
}

export interface WaitForCardResult {
  outcome: WaitOutcome;
  /** The `board wait` shell exit code this outcome maps to. */
  exitCode: 0 | 2 | 3 | 124;
  card: Record<string, unknown> | null;
  lastListKind: string | null;
}

const WAIT_EXIT_CODES: Record<Exclude<WaitOutcome, "timeout">, 0 | 2 | 3> = {
  review: 0,
  done: 2,
  blocked: 3,
};

function abortError(): BoardError {
  return new BoardError("board_wait aborted");
}

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return Promise.reject(abortError());
  return new Promise((resolve, reject) => {
    if (!signal) {
      setTimeout(resolve, ms);
      return;
    }
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      reject(abortError());
    };
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

function parseLabels(labels: string | string[] | undefined): string[] | undefined {
  if (labels === undefined) return undefined;
  const list = Array.isArray(labels) ? labels : [labels];
  const out: string[] = [];
  for (const item of list) {
    for (const part of String(item).split(",")) {
      const trimmed = part.trim();
      if (trimmed) out.push(trimmed);
    }
  }
  return out.length > 0 ? out : undefined;
}

export interface BoardClientOptions {
  url: string;
  token: string;
  fetchFn?: typeof fetch;
  /** Called when the server answers 401 so the session cache can be cleared. */
  onAuthError?: () => void;
}

export interface BoardStatus {
  url: string;
  reachable: boolean;
  healthStatus: string | null;
  tokenValid: boolean;
  projectCount: number | null;
  error?: string;
}

interface ProjectRecord {
  id?: string;
  [key: string]: unknown;
}

export class BoardClient {
  readonly url: string;
  readonly #token: string;
  readonly #fetchFn: typeof fetch;
  readonly #onAuthError?: () => void;

  constructor(options: BoardClientOptions) {
    const url = normalizeBoardUrl(options.url);
    if (!url) throw new BoardError("invalid board url");
    this.url = url;
    this.#token = options.token;
    this.#fetchFn = options.fetchFn ?? fetch;
    this.#onAuthError = options.onAuthError;
  }

  async #fetch(
    method: string,
    path: string,
    options: { payload?: unknown; auth?: boolean; accept?: string; signal?: AbortSignal } = {},
  ): Promise<Response> {
    const headers: Record<string, string> = { Accept: options.accept ?? "application/json" };
    if (options.auth !== false && this.#token) headers.Authorization = `Bearer ${this.#token}`;
    const init: RequestInit = { method, headers };
    if (options.signal) init.signal = options.signal;
    if (options.payload !== undefined) {
      headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(options.payload);
    }

    let response: Response;
    try {
      response = await this.#fetchFn(`${this.url}${path}`, init);
    } catch (err) {
      if (options.signal?.aborted) throw new BoardError("board request aborted");
      const reason = err instanceof Error ? err.message : String(err);
      throw new BoardError(redactToken(`could not reach board at ${this.url}: ${reason}`, this.#token));
    }

    if (response.status === 401) {
      this.#onAuthError?.();
      throw new BoardAuthError();
    }
    if (response.status < 200 || response.status >= 300) {
      const raw = await response.text().catch(() => "");
      let body: unknown;
      if (raw) {
        try {
          body = JSON.parse(raw);
        } catch {
          body = raw;
        }
      }
      let message: string | undefined;
      if (typeof body === "object" && body !== null) {
        const record = body as Record<string, unknown>;
        const candidate = record.error ?? record.message;
        if (typeof candidate === "string" && candidate) message = candidate;
      } else if (typeof body === "string" && body) {
        message = body;
      }
      throw new BoardError(
        redactToken(`board request failed (HTTP ${response.status}): ${message ?? "request failed"}`, this.#token),
        response.status,
      );
    }
    return response;
  }

  async #request(method: string, path: string, payload?: unknown, auth = true, signal?: AbortSignal): Promise<unknown> {
    const response = await this.#fetch(method, path, { payload, auth, signal });
    const raw = await response.text().catch(() => "");
    if (!raw) return undefined;
    try {
      return JSON.parse(raw);
    } catch {
      return raw;
    }
  }

  /** The token's single project (tokens are project-scoped); errors when 0 or >1 are visible. */
  async resolveProjectId(explicit?: string): Promise<string> {
    if (explicit) return explicit;
    const projects = (await this.#request("GET", "/api/projects")) as unknown;
    if (!Array.isArray(projects) || projects.length === 0) {
      throw new BoardError("no project visible to this token");
    }
    if (projects.length > 1) {
      const ids = (projects as ProjectRecord[]).map((p) => String(p?.id ?? "")).filter(Boolean).join(", ");
      throw new BoardError(`token sees multiple projects (${ids}); the plugin requires exactly one`);
    }
    const id = (projects[0] as ProjectRecord)?.id;
    if (typeof id !== "string" || !id) throw new BoardError("no project visible to this token");
    return id;
  }

  async listCards(options: { listKind?: string; projectId?: string; signal?: AbortSignal } = {}): Promise<Record<string, unknown>[]> {
    const projectId = await this.resolveProjectId(options.projectId);
    const board = (await this.#request(
      "GET",
      `/api/projects/${encodeURIComponent(projectId)}/board`,
      undefined,
      true,
      options.signal,
    )) as {
      lists?: { kind?: string; cards?: Record<string, unknown>[] }[];
    };
    const cards: Record<string, unknown>[] = [];
    for (const list of board?.lists ?? []) {
      for (const card of list.cards ?? []) {
        if (card && typeof card === "object") {
          const stamped: Record<string, unknown> = { ...card };
          stamped.list_kind = (card.list_kind as string) ?? list.kind;
          cards.push(stamped);
        }
      }
    }
    const wanted = options.listKind ? normalizeListKind(options.listKind) : "";
    if (!wanted) return cards;
    return cards.filter((c) => normalizeListKind(String(c.list_kind ?? "")) === wanted);
  }

  async getCard(cardId: string, signal?: AbortSignal): Promise<unknown> {
    return this.#request("GET", `/api/cards/${encodeURIComponent(cardId)}`, undefined, true, signal);
  }

  async createCard(input: {
    title: string;
    listKind?: string;
    priority?: string;
    description?: string;
    labels?: string | string[];
    projectId?: string;
  }): Promise<unknown> {
    const projectId = await this.resolveProjectId(input.projectId);
    const payload: Record<string, unknown> = { project_id: projectId, title: input.title };
    if (input.listKind) payload.list_kind = normalizeListKind(input.listKind);
    if (input.priority) payload.priority = input.priority;
    if (input.description !== undefined) payload.description = input.description;
    const labels = parseLabels(input.labels);
    if (labels) payload.labels = labels;
    return this.#request("POST", "/api/cards", payload);
  }

  async updateCard(
    cardId: string,
    fields: {
      title?: string;
      description?: string;
      priority?: string;
      labels?: string | string[];
      listKind?: string;
    },
  ): Promise<unknown> {
    const payload: Record<string, unknown> = {};
    if (fields.title !== undefined) payload.title = fields.title;
    if (fields.description !== undefined) payload.description = fields.description;
    if (fields.priority !== undefined) payload.priority = fields.priority;
    const labels = parseLabels(fields.labels);
    if (labels) payload.labels = labels;
    if (fields.listKind) payload.list_kind = normalizeListKind(fields.listKind);
    if (Object.keys(payload).length === 0) throw new BoardError("nothing to update");
    return this.#request("PATCH", `/api/cards/${encodeURIComponent(cardId)}`, payload);
  }

  async moveCard(cardId: string, kind: string): Promise<unknown> {
    const normalized = normalizeListKind(kind);
    if (!normalized) throw new BoardError("move target kind is required");
    return this.#request("PATCH", `/api/cards/${encodeURIComponent(cardId)}`, { list_kind: normalized });
  }

  async commentCard(cardId: string, text: string): Promise<unknown> {
    if (!text?.trim()) throw new BoardError("comment text is required");
    return this.#request("POST", `/api/cards/${encodeURIComponent(cardId)}/comments`, { body: text });
  }

  /** Submit an AI reviewer session's structured verdict (review-scoped token). */
  async submitReviewVerdict(
    cardId: string,
    input: { verdict: string; feedback?: string },
  ): Promise<unknown> {
    return this.#request("POST", `/api/cards/${encodeURIComponent(cardId)}/review-verdict`, {
      verdict: input.verdict,
      feedback: input.feedback ?? "",
    });
  }

  /** List every link involving a card, from that card's perspective. */
  async listLinks(cardId: string, signal?: AbortSignal): Promise<unknown> {
    return this.#request("GET", `/api/cards/${encodeURIComponent(cardId)}/links`, undefined, true, signal);
  }

  /** Create a relation link from a card to another card id or ticket key. */
  async createLink(cardId: string, input: { relation: string; target: string }): Promise<unknown> {
    return this.#request("POST", `/api/cards/${encodeURIComponent(cardId)}/links`, {
      relation: input.relation,
      target: input.target,
    });
  }

  /** Remove a link the card is involved in (either direction). */
  async deleteLink(cardId: string, linkId: string): Promise<unknown> {
    return this.#request("DELETE", `/api/cards/${encodeURIComponent(cardId)}/links/${encodeURIComponent(linkId)}`);
  }

  async assignCard(cardId: string, agentSlug: string): Promise<unknown> {
    if (!agentSlug?.trim()) throw new BoardError("agent slug is required");
    const card = (await this.getCard(cardId)) as { project_id?: string } | null;
    const projectId = card?.project_id;
    let pinned: string | undefined;
    if (projectId) {
      const listing = (await this.#request(
        "GET",
        `/api/projects/${encodeURIComponent(projectId)}/agents`,
      )) as { agents?: { id?: string; slug?: string }[] };
      pinned = listing?.agents?.find((a) => a && (a.slug === agentSlug || a.id === agentSlug))?.id;
    }
    const payload = pinned ? { pinned_agent_id: pinned } : { pinned_agent_slug: agentSlug };
    return this.#request("PATCH", `/api/cards/${encodeURIComponent(cardId)}`, payload);
  }

  /** List a card's image attachment metadata (no bytes). */
  async listAttachments(cardId: string): Promise<unknown[]> {
    const body = await this.#request("GET", `/api/cards/${encodeURIComponent(cardId)}/attachments`);
    return Array.isArray(body) ? body : [];
  }

  /** Upload one image with the same JSON payload as `board upload`. */
  async uploadAttachment(
    cardId: string,
    input: { filename: string; contentType: string; data: Uint8Array },
  ): Promise<unknown> {
    const filename = String(input.filename ?? "").trim();
    if (!filename) throw new BoardError("filename is required");
    const contentType = String(input.contentType ?? "").trim().toLowerCase();
    if (!IMAGE_CONTENT_TYPES.includes(contentType as (typeof IMAGE_CONTENT_TYPES)[number])) {
      throw new BoardError("unsupported attachment type: only PNG, JPEG, GIF and WebP images are allowed");
    }
    if (input.data.byteLength === 0) throw new BoardError("attachment data must not be empty");
    if (input.data.byteLength > MAX_ATTACHMENT_BYTES) {
      throw new BoardError(`attachment exceeds the ${MAX_ATTACHMENT_BYTES}-byte limit`);
    }
    if (sniffImageContentType(input.data) !== contentType) {
      throw new BoardError("attachment content does not match its declared image type");
    }
    return this.#request("POST", `/api/cards/${encodeURIComponent(cardId)}/attachments`, {
      filename,
      content_type: contentType,
      data_base64: encodeBase64(input.data),
    });
  }

  /** Download one attachment's raw bytes (the route returns an image, not JSON). */
  async downloadAttachment(
    cardId: string,
    attachmentId: string,
    signal?: AbortSignal,
  ): Promise<{ data: Uint8Array; contentType: string | null; filename: string | null }> {
    const response = await this.#fetch(
      "GET",
      `/api/cards/${encodeURIComponent(cardId)}/attachments/${encodeURIComponent(attachmentId)}`,
      { accept: "*/*", signal },
    );
    const data = new Uint8Array(await response.arrayBuffer());
    const disposition = response.headers.get("content-disposition") ?? "";
    const filename = /\bfilename="?([^";]+)"?/i.exec(disposition)?.[1] ?? null;
    return { data, contentType: response.headers.get("content-type"), filename };
  }

  /**
   * The native equivalent of `board wait <card-id>`: poll until the card
   * reaches review/done/blocked, or return a `timeout` result at the
   * bounded deadline. The result carries the CLI's exit code.
   */
  async waitForCard(cardId: string, options: WaitForCardOptions = {}): Promise<WaitForCardResult> {
    const timeoutSeconds = options.timeoutSeconds ?? DEFAULT_WAIT_TIMEOUT_SECONDS;
    const intervalSeconds = options.intervalSeconds ?? DEFAULT_WAIT_INTERVAL_SECONDS;
    if (!Number.isFinite(timeoutSeconds) || timeoutSeconds < 0) {
      throw new BoardError("timeout_seconds must be a non-negative number");
    }
    if (timeoutSeconds > MAX_WAIT_TIMEOUT_SECONDS) {
      throw new BoardError(`timeout_seconds must be at most ${MAX_WAIT_TIMEOUT_SECONDS}`);
    }
    if (!Number.isFinite(intervalSeconds) || intervalSeconds < 0) {
      throw new BoardError("interval_seconds must be a non-negative number");
    }
    const intervalMs = Math.max(MIN_WAIT_INTERVAL_SECONDS, intervalSeconds) * 1000;
    const deadline = Date.now() + timeoutSeconds * 1000;
    let lastCard: Record<string, unknown> | null = null;
    let lastListKind: string | null = null;

    for (;;) {
      if (options.signal?.aborted) throw abortError();
      const card = (await this.getCard(cardId, options.signal)) as Record<string, unknown> | null;
      lastCard = card && typeof card === "object" ? card : null;
      let rawKind = lastCard?.list_kind;
      if (!rawKind && lastCard?.project_id) {
        const cards = await this.listCards({ projectId: String(lastCard.project_id), signal: options.signal });
        rawKind = cards.find((c) => String(c.id ?? "") === cardId)?.list_kind;
        if (rawKind && lastCard) lastCard.list_kind = rawKind;
      }
      lastListKind = normalizeListKind(String(rawKind ?? "")) || null;
      if (lastListKind === "review" || lastListKind === "done" || lastListKind === "blocked") {
        return { outcome: lastListKind, exitCode: WAIT_EXIT_CODES[lastListKind], card: lastCard, lastListKind };
      }

      const remaining = deadline - Date.now();
      if (remaining <= 0) {
        return { outcome: "timeout", exitCode: 124, card: lastCard, lastListKind };
      }
      await sleep(Math.min(intervalMs, remaining), options.signal);
    }
  }

  /**
   * Liveness (unauthenticated `GET /healthz`) plus token validity
   * (`GET /api/projects`). Never throws for a 401: a rejected token
   * reports `tokenValid: false` and clears the session cache instead.
   */
  async status(): Promise<BoardStatus> {
    let healthStatus: string | null = null;
    let reachable = false;
    try {
      const health = (await this.#request("GET", "/healthz", undefined, false)) as { status?: string } | undefined;
      reachable = true;
      healthStatus = typeof health?.status === "string" ? health.status : "ok";
    } catch {
      return { url: this.url, reachable: false, healthStatus: null, tokenValid: false, projectCount: null, error: "board unreachable" };
    }

    try {
      const projects = (await this.#request("GET", "/api/projects")) as unknown;
      return {
        url: this.url,
        reachable,
        healthStatus,
        tokenValid: true,
        projectCount: Array.isArray(projects) ? projects.length : null,
      };
    } catch (err) {
      if (err instanceof BoardAuthError) {
        return { url: this.url, reachable, healthStatus, tokenValid: false, projectCount: null, error: err.message };
      }
      const message = err instanceof Error ? err.message : "request failed";
      return {
        url: this.url,
        reachable,
        healthStatus,
        tokenValid: false,
        projectCount: null,
        error: redactToken(message, this.#token),
      };
    }
  }
}

export type BoardClientResolver = (sessionID: string, signal?: AbortSignal) => Promise<BoardClient>;

export interface BoardClientResolverDeps {
  cache: SessionCredentialCache;
  /** Plugin `url` option: fallback base URL when a prompt carried only a token. */
  defaultUrl?: string;
  /** Loads a session's recent messages (e.g. `ctx.session.context`) for the cache-miss scan. */
  loadMessages?: (sessionID: string) => Promise<readonly unknown[]>;
  fetchFn?: typeof fetch;
}

/**
 * Resolve a BoardClient for a session: cached prompt credentials first,
 * then a one-time scan of recent session messages, else a sanitized
 * "no board credentials" error pointing at the CLI fallback. A 401 from
 * any request clears that session's cache entry via `onAuthError`.
 */
export function createBoardClientResolver(deps: BoardClientResolverDeps): BoardClientResolver {
  return async (sessionID: string) => {
    let credentials = deps.cache.get(sessionID);
    if (!credentials && deps.loadMessages) {
      try {
        const messages = await deps.loadMessages(sessionID);
        credentials = deps.cache.observeMessages(sessionID, messages, deps.defaultUrl);
      } catch {
        // Scanning is best-effort; fall through to the no-credentials error.
      }
    }
    const url = credentials?.url ?? deps.defaultUrl;
    if (!credentials?.token || !url) {
      throw new BoardError(
        "no board credentials for this session (no BOARD_TOKEN/BOARD_URL dispatch prompt seen); " +
          "use the board CLI fallback with BOARD_TOKEN=/BOARD_URL= prefixes",
      );
    }
    return new BoardClient({
      url,
      token: credentials.token,
      fetchFn: deps.fetchFn,
      onAuthError: () => deps.cache.clear(sessionID),
    });
  };
}

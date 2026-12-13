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

  async #request(method: string, path: string, payload?: unknown, auth = true): Promise<unknown> {
    const headers: Record<string, string> = { Accept: "application/json" };
    if (auth && this.#token) headers.Authorization = `Bearer ${this.#token}`;
    const init: RequestInit = { method, headers };
    if (payload !== undefined) {
      headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(payload);
    }

    let response: Response;
    try {
      response = await this.#fetchFn(`${this.url}${path}`, init);
    } catch (err) {
      const reason = err instanceof Error ? err.message : String(err);
      throw new BoardError(redactToken(`could not reach board at ${this.url}: ${reason}`, this.#token));
    }

    const raw = await response.text().catch(() => "");
    let body: unknown;
    if (raw) {
      try {
        body = JSON.parse(raw);
      } catch {
        body = raw;
      }
    }

    if (response.status === 401) {
      this.#onAuthError?.();
      throw new BoardAuthError();
    }
    if (response.status < 200 || response.status >= 300) {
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
    return body;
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

  async listCards(options: { listKind?: string; projectId?: string } = {}): Promise<Record<string, unknown>[]> {
    const projectId = await this.resolveProjectId(options.projectId);
    const board = (await this.#request("GET", `/api/projects/${encodeURIComponent(projectId)}/board`)) as {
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

  async getCard(cardId: string): Promise<unknown> {
    return this.#request("GET", `/api/cards/${encodeURIComponent(cardId)}`);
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

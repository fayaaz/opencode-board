// Tiny fake board HTTP server for the plugin tests. It records every
// request (method, path, auth header, JSON body) and answers with the
// same shapes the real board returns for the routes the `board` CLI uses.

export const VALID_TOKEN = "a".repeat(64);
export const ROTATED_TOKEN = "b".repeat(64);
export const OTHER_TOKEN = "c".repeat(64);

export interface RecordedRequest {
  method: string;
  path: string;
  auth: string | null;
  body: unknown;
}

export interface FakeBoard {
  url: string;
  requests: RecordedRequest[];
  setValidToken(token: string): void;
  setProjects(projects: { id: string }[]): void;
  stop(): void;
}

const CARDS: Record<string, Record<string, unknown>> = {
  "card-1": { id: "card-1", title: "In flight card", project_id: "proj-1" },
  "card-2": { id: "card-2", title: "Ready card", project_id: "proj-1" },
  "card-3": { id: "card-3", title: "Review card", project_id: "proj-1" },
};

export function startFakeBoard(opts?: { validToken?: string; projects?: { id: string }[] }): FakeBoard {
  let validToken = opts?.validToken ?? VALID_TOKEN;
  let projects = opts?.projects ?? [{ id: "proj-1" }];
  const requests: RecordedRequest[] = [];

  const server = Bun.serve({
    port: 0,
    async fetch(req) {
      const url = new URL(req.url);
      const auth = req.headers.get("authorization");
      let body: unknown;
      if (req.method !== "GET") {
        body = await req.json().catch(() => undefined);
      }
      requests.push({ method: req.method, path: url.pathname, auth, body });

      const json = (data: unknown, status = 200) =>
        new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
      const authed = auth === `Bearer ${validToken}`;

      if (url.pathname === "/healthz") return json({ status: "ok" });
      if (!authed) return json({ error: "unauthorized" }, 401);

      if (url.pathname === "/api/projects") return json(projects);

      const boardMatch = url.pathname.match(/^\/api\/projects\/([^/]+)\/board$/);
      if (boardMatch && req.method === "GET") {
        return json({
          lists: [
            { kind: "in_progress", cards: [CARDS["card-1"]] },
            { kind: "ready", cards: [CARDS["card-2"]] },
            { kind: "review", cards: [CARDS["card-3"]] },
          ],
        });
      }

      const agentsMatch = url.pathname.match(/^\/api\/projects\/([^/]+)\/agents$/);
      if (agentsMatch && req.method === "GET") {
        return json({
          agents: [
            { id: "agent-111", slug: "reviewer" },
            { id: "agent-222", slug: "builder" },
          ],
        });
      }

      if (url.pathname === "/api/cards" && req.method === "POST") {
        return json({ id: "card-new", ...(typeof body === "object" && body ? body : {}) }, 201);
      }

      const cardMatch = url.pathname.match(/^\/api\/cards\/([^/]+)$/);
      if (cardMatch) {
        const id = decodeURIComponent(cardMatch[1]);
        if (id === "leaky-card") {
          // Deliberately echo the caller's token in the error body: the
          // client must redact it from any message it surfaces.
          return json({ error: `boom ${validToken}` }, 500);
        }
        const card = CARDS[id];
        if (!card) return json({ error: "not found" }, 404);
        if (req.method === "GET") return json(card);
        if (req.method === "PATCH") return json({ ...card, ...(typeof body === "object" && body ? body : {}) });
      }

      const commentsMatch = url.pathname.match(/^\/api\/cards\/([^/]+)\/comments$/);
      if (commentsMatch && req.method === "POST") {
        return json({ id: "comment-1", body: (body as { body?: string })?.body }, 201);
      }

      return json({ error: "unhandled fake route" }, 404);
    },
  });

  return {
    url: `http://127.0.0.1:${server.port}`,
    requests,
    setValidToken(token) {
      validToken = token;
    },
    setProjects(next) {
      projects = next;
    },
    stop() {
      server.stop(true);
    },
  };
}

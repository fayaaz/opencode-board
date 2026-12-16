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

export interface FakeAttachment {
  id: string;
  card_id: string;
  filename: string;
  content_type: string;
  data: Uint8Array;
}

export interface StoredLink {
  id: string;
  source_card_id: string;
  target_card_id: string;
  relation: string;
}

export interface FakeBoard {
  url: string;
  requests: RecordedRequest[];
  setValidToken(token: string): void;
  setProjects(projects: { id: string }[]): void;
  setCardKind(cardId: string, kind: string | undefined): void;
  /** Fires on every `GET /api/cards/{id}` (before the response is built). */
  setOnCardGet(hook: ((cardId: string, count: number) => void) | undefined): void;
  addAttachment(cardId: string, attachment: Omit<FakeAttachment, "card_id">): void;
  stop(): void;
}

const CARDS: Record<string, Record<string, unknown>> = {
  "card-1": { id: "card-1", title: "In flight card", project_id: "proj-1", list_kind: "in_progress" },
  "card-2": { id: "card-2", title: "Ready card", project_id: "proj-1", list_kind: "ready" },
  "card-3": { id: "card-3", title: "Review card", project_id: "proj-1", list_kind: "review" },
  "card-4": { id: "card-4", title: "Done card", project_id: "proj-1", list_kind: "done" },
  "card-5": { id: "card-5", title: "Blocked card", project_id: "proj-1", list_kind: "blocked" },
};

export function startFakeBoard(opts?: { validToken?: string; projects?: { id: string }[] }): FakeBoard {
  let validToken = opts?.validToken ?? VALID_TOKEN;
  let projects = opts?.projects ?? [{ id: "proj-1" }];
  const requests: RecordedRequest[] = [];
  const cards: Record<string, Record<string, unknown>> = Object.fromEntries(
    Object.entries(CARDS).map(([id, card]) => [id, { ...card }]),
  );
  const attachments = new Map<string, FakeAttachment[]>();
  const cardGetCounts = new Map<string, number>();
  let onCardGet: ((cardId: string, count: number) => void) | undefined;
  let nextAttachmentId = 1;

  // Card links (migration 0034): stored source -> target + relation, and
  // rendered from the perspective of whichever card the route names, like
  // the real board (direction/card_id/ticket_key/title/... describe the
  // OTHER card). Seeded with card-1 --blocks--> card-2 as link-1.
  const storedLinks: StoredLink[] = [
    { id: "link-1", source_card_id: "card-1", target_card_id: "card-2", relation: "blocks" },
  ];
  let nextLinkId = 2;
  const ticketKeyFor = (cardId: string): string => {
    const suffix = cardId.replace(/^card-/, "");
    return `PROJ-${suffix}`;
  };
  const listNameFor = (kind: unknown): string | null => {
    switch (kind) {
      case "backlog":
        return "Backlog";
      case "ready":
        return "Ready";
      case "in_progress":
        return "In Progress";
      case "review":
        return "Review";
      case "done":
        return "Done";
      case "blocked":
        return "Blocked";
      default:
        return null;
    }
  };
  const linkView = (link: StoredLink, perspectiveCardId: string) => {
    const outgoing = link.source_card_id === perspectiveCardId;
    const otherId = outgoing ? link.target_card_id : link.source_card_id;
    const other = cards[otherId];
    const listKind = (other?.list_kind as string | undefined) ?? null;
    return {
      id: link.id,
      project_id: "proj-1",
      source_card_id: link.source_card_id,
      target_card_id: link.target_card_id,
      relation: link.relation,
      direction: outgoing ? "outgoing" : "incoming",
      card_id: otherId,
      ticket_key: other ? ticketKeyFor(otherId) : null,
      title: (other?.title as string | undefined) ?? null,
      list_kind: listKind,
      list_name: other ? listNameFor(listKind) : null,
      status: listKind,
      missing: !other,
      created_by: "user-1",
      created_at: "2026-12-13T00:00:00Z",
    };
  };
  const linksFor = (cardId: string) =>
    storedLinks
      .filter((l) => l.source_card_id === cardId || l.target_card_id === cardId)
      .map((l) => linkView(l, cardId));
  const resolveLinkTarget = (target: string): string | undefined => {
    const trimmed = target.trim();
    if (cards[trimmed]) return trimmed;
    return Object.keys(cards).find((id) => ticketKeyFor(id).toLowerCase() === trimmed.toLowerCase());
  };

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
            { kind: "in_progress", cards: [cards["card-1"]] },
            { kind: "ready", cards: [cards["card-2"]] },
            { kind: "review", cards: [cards["card-3"]] },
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

      const attachmentsMatch = url.pathname.match(/^\/api\/cards\/([^/]+)\/attachments$/);
      if (attachmentsMatch) {
        const cardId = decodeURIComponent(attachmentsMatch[1]);
        if (cardId === "leaky-card") {
          // Deliberately echo the caller's token in the error body: the
          // client must redact it from any message it surfaces.
          return json({ error: `boom ${validToken}` }, 500);
        }
        const card = cards[cardId];
        if (!card) return json({ error: "not found" }, 404);

        if (req.method === "GET") {
          return json((attachments.get(cardId) ?? []).map(({ data: _data, ...meta }) => meta));
        }
        if (req.method === "POST") {
          const payload = (body ?? {}) as {
            filename?: string;
            content_type?: string;
            data_base64?: string;
          };
          const data = Uint8Array.from(Buffer.from(String(payload.data_base64 ?? ""), "base64"));
          const id = `att-${nextAttachmentId++}`;
          const attachment: FakeAttachment = {
            id,
            card_id: cardId,
            filename: String(payload.filename ?? "image"),
            content_type: String(payload.content_type ?? "application/octet-stream"),
            data,
          };
          const list = attachments.get(cardId) ?? [];
          list.push(attachment);
          attachments.set(cardId, list);
          const { data: _data, ...meta } = attachment;
          return json(
            {
              ...meta,
              size_bytes: data.byteLength,
              uploaded_by: null,
              uploader_name: "agent",
              sent_to_agent: true,
              sent_at: "2026-12-13T00:00:00Z",
              created_at: "2026-12-13T00:00:00Z",
              url: `/api/cards/${cardId}/attachments/${id}`,
            },
            201,
          );
        }
      }

      const attachmentMatch = url.pathname.match(/^\/api\/cards\/([^/]+)\/attachments\/([^/]+)$/);
      if (attachmentMatch && req.method === "GET") {
        const cardId = decodeURIComponent(attachmentMatch[1]);
        const attachmentId = decodeURIComponent(attachmentMatch[2]);
        if (attachmentId === "leaky-att") {
          return json({ error: `boom ${validToken}` }, 500);
        }
        const attachment = (attachments.get(cardId) ?? []).find((a) => a.id === attachmentId);
        if (!attachment) return json({ error: "not found" }, 404);
        return new Response(attachment.data, {
          status: 200,
          headers: {
            "Content-Type": attachment.content_type,
            "Content-Disposition": `attachment; filename="${attachment.filename}"`,
          },
        });
      }

      const cardMatch = url.pathname.match(/^\/api\/cards\/([^/]+)$/);
      if (cardMatch) {
        const id = decodeURIComponent(cardMatch[1]);
        if (id === "leaky-card") {
          // Deliberately echo the caller's token in the error body: the
          // client must redact it from any message it surfaces.
          return json({ error: `boom ${validToken}` }, 500);
        }
        const card = cards[id];
        if (!card) return json({ error: "not found" }, 404);
        if (req.method === "GET") {
          const count = (cardGetCounts.get(id) ?? 0) + 1;
          cardGetCounts.set(id, count);
          onCardGet?.(id, count);
          return json(card);
        }
        if (req.method === "PATCH") return json({ ...card, ...(typeof body === "object" && body ? body : {}) });
      }

      const commentsMatch = url.pathname.match(/^\/api\/cards\/([^/]+)\/comments$/);
      if (commentsMatch && req.method === "POST") {
        return json({ id: "comment-1", body: (body as { body?: string })?.body }, 201);
      }

      const reviewVerdictMatch = url.pathname.match(/^\/api\/cards\/([^/]+)\/review-verdict$/);
      if (reviewVerdictMatch && req.method === "POST") {
        const cardId = decodeURIComponent(reviewVerdictMatch[1]);
        const payload = (typeof body === "object" && body ? body : {}) as {
          verdict?: unknown;
          feedback?: unknown;
        };
        return json(
          {
            recorded: true,
            card_id: cardId,
            verdict: payload.verdict,
            feedback: typeof payload.feedback === "string" ? payload.feedback : "",
          },
          201,
        );
      }

      const linksMatch = url.pathname.match(/^\/api\/cards\/([^/]+)\/links$/);
      if (linksMatch) {
        const cardId = decodeURIComponent(linksMatch[1]);
        if (cardId === "leaky-card") {
          // Same token-echo trap as card/attachment routes: the client
          // must redact the token from any error it surfaces.
          return json({ error: `boom ${validToken}` }, 500);
        }
        if (!cards[cardId]) return json({ error: "not found" }, 404);
        if (req.method === "GET") {
          return json({ card_id: cardId, links: linksFor(cardId) });
        }
        if (req.method === "POST") {
          const payload = (typeof body === "object" && body ? body : {}) as {
            relation?: unknown;
            target?: unknown;
          };
          const relation = typeof payload.relation === "string" ? payload.relation.trim() : "";
          const target = typeof payload.target === "string" ? payload.target.trim() : "";
          if (!relation) return json({ error: "relation is required" }, 400);
          if (!target) return json({ error: "target is required" }, 400);
          const targetCardId = resolveLinkTarget(target);
          if (!targetCardId) return json({ error: "target not found" }, 404);
          if (targetCardId === cardId) return json({ error: "cannot link a card to itself" }, 400);
          if (
            storedLinks.some(
              (l) => l.source_card_id === cardId && l.target_card_id === targetCardId && l.relation === relation,
            )
          ) {
            return json({ error: "duplicate link" }, 409);
          }
          const link: StoredLink = {
            id: `link-${nextLinkId++}`,
            source_card_id: cardId,
            target_card_id: targetCardId,
            relation,
          };
          storedLinks.push(link);
          return json({ link: linkView(link, cardId), links: linksFor(cardId) }, 201);
        }
      }

      const linkDeleteMatch = url.pathname.match(/^\/api\/cards\/([^/]+)\/links\/([^/]+)$/);
      if (linkDeleteMatch && req.method === "DELETE") {
        const cardId = decodeURIComponent(linkDeleteMatch[1]);
        const linkId = decodeURIComponent(linkDeleteMatch[2]);
        const index = storedLinks.findIndex(
          (l) =>
            l.id === linkId && (l.source_card_id === cardId || l.target_card_id === cardId),
        );
        if (index < 0) return json({ error: "link not found" }, 404);
        storedLinks.splice(index, 1);
        return json({ deleted: true, links: linksFor(cardId) });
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
    setCardKind(cardId, kind) {
      const card = cards[cardId];
      if (!card) return;
      if (kind === undefined) delete card.list_kind;
      else card.list_kind = kind;
    },
    setOnCardGet(hook) {
      onCardGet = hook;
    },
    addAttachment(cardId, attachment) {
      const list = attachments.get(cardId) ?? [];
      list.push({ ...attachment, card_id: cardId });
      attachments.set(cardId, list);
    },
    stop() {
      server.stop(true);
    },
  };
}

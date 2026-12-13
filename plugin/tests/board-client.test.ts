import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { BoardClient, normalizeListKind, redactToken } from "../src/board-client.ts";
import { OTHER_TOKEN, ROTATED_TOKEN, VALID_TOKEN, startFakeBoard, type FakeBoard } from "./fake-board.ts";

let board: FakeBoard;

beforeEach(() => {
  board = startFakeBoard();
});

afterEach(() => {
  board.stop();
});

function client(token: string = VALID_TOKEN, onAuthError?: () => void): BoardClient {
  return new BoardClient({ url: board.url, token, onAuthError });
}

describe("normalizeListKind", () => {
  test("matches the board CLI normalization", () => {
    expect(normalizeListKind("in-progress")).toBe("in_progress");
    expect(normalizeListKind("In Progress")).toBe("in_progress");
    expect(normalizeListKind("inprogress")).toBe("in_progress");
    expect(normalizeListKind(" READY ")).toBe("ready");
    expect(normalizeListKind("done")).toBe("done");
    const uuid = "123e4567-e89b-12d3-a456-426614174000";
    expect(normalizeListKind(uuid)).toBe(uuid);
  });
});

describe("redactToken", () => {
  test("removes every occurrence of the token", () => {
    const out = redactToken(`failed ${VALID_TOKEN} and ${VALID_TOKEN} again`, VALID_TOKEN);
    expect(out).not.toContain(VALID_TOKEN);
    expect(out).toContain("[redacted]");
  });
});

describe("BoardClient requests", () => {
  test("sends the bearer token and parses JSON", async () => {
    const card = (await client().getCard("card-1")) as { id: string };
    expect(card.id).toBe("card-1");
    expect(board.requests).toHaveLength(1);
    expect(board.requests[0]).toMatchObject({ method: "GET", path: "/api/cards/card-1", auth: `Bearer ${VALID_TOKEN}` });
  });

  test("listCards flattens the board, stamps list_kind, and filters normalized kinds", async () => {
    const all = (await client().listCards()) as { id: string; list_kind: string }[];
    expect(all.map((c) => c.id)).toEqual(["card-1", "card-2", "card-3"]);
    expect(all[0].list_kind).toBe("in_progress");

    const filtered = (await client().listCards({ listKind: "in-progress" })) as { id: string }[];
    expect(filtered.map((c) => c.id)).toEqual(["card-1"]);
    const paths = board.requests.map((r) => `${r.method} ${r.path}`);
    expect(paths).toContain("GET /api/projects");
    expect(paths).toContain("GET /api/projects/proj-1/board");
  });

  test("resolveProjectId errors when zero or multiple projects are visible", async () => {
    board.setProjects([]);
    await expect(client().resolveProjectId()).rejects.toThrow(/no project visible/);

    board.setProjects([{ id: "proj-1" }, { id: "proj-2" }]);
    const err = (await client().resolveProjectId().catch((e: unknown) => e)) as Error;
    expect(err).toBeInstanceOf(Error);
    expect(err.message).toMatch(/multiple projects/);
    expect(err.message).not.toContain(VALID_TOKEN);
  });

  test("createCard resolves the project and normalizes list_kind and labels", async () => {
    await client().createCard({
      title: "Follow-up",
      listKind: "in-progress",
      priority: "high",
      labels: "cli, follow-up",
      description: "details",
    });
    const create = board.requests.find((r) => r.method === "POST" && r.path === "/api/cards");
    expect(create?.body).toEqual({
      project_id: "proj-1",
      title: "Follow-up",
      list_kind: "in_progress",
      priority: "high",
      labels: ["cli", "follow-up"],
      description: "details",
    });
  });

  test("updateCard rejects an empty payload without a request", async () => {
    await expect(client().updateCard("card-1", {})).rejects.toThrow(/nothing to update/);
    expect(board.requests).toHaveLength(0);
  });

  test("moveCard patches the normalized list_kind", async () => {
    await client().moveCard("card-1", "Review");
    const patch = board.requests.find((r) => r.method === "PATCH");
    expect(patch?.path).toBe("/api/cards/card-1");
    expect(patch?.body).toEqual({ list_kind: "review" });
  });

  test("commentCard posts the body and rejects empty text", async () => {
    await client().commentCard("card-1", "Outcome: done");
    const post = board.requests.find((r) => r.path === "/api/cards/card-1/comments");
    expect(post?.method).toBe("POST");
    expect(post?.body).toEqual({ body: "Outcome: done" });

    await expect(client().commentCard("card-1", "  ")).rejects.toThrow(/comment/);
  });

  test("assignCard resolves a known slug to its agent id, else sends the slug", async () => {
    await client().assignCard("card-1", "reviewer");
    let patch = board.requests.filter((r) => r.method === "PATCH").at(-1);
    expect(patch?.body).toEqual({ pinned_agent_id: "agent-111" });

    await client().assignCard("card-1", "build");
    patch = board.requests.filter((r) => r.method === "PATCH").at(-1);
    expect(patch?.body).toEqual({ pinned_agent_slug: "build" });
  });

  test("a 401 throws a sanitized expired/revoked error and fires onAuthError", async () => {
    let cleared = false;
    const err = (await client(ROTATED_TOKEN, () => {
      cleared = true;
    })
      .getCard("card-1")
      .catch((e: unknown) => e)) as Error;
    expect(err).toBeInstanceOf(Error);
    expect(err.message).toMatch(/401/);
    expect(err.message).toMatch(/expired or revoked/);
    expect(err.message).not.toContain(ROTATED_TOKEN);
    expect(cleared).toBe(true);
  });

  test("server error text never leaks the token", async () => {
    const err = (await client()
      .getCard("leaky-card")
      .catch((e: unknown) => e)) as Error;
    expect(err).toBeInstanceOf(Error);
    expect(err.message).toMatch(/500/);
    expect(err.message).not.toContain(VALID_TOKEN);
  });
});

describe("BoardClient.status", () => {
  test("reports health plus token validity via /api/projects", async () => {
    const status = await client().status();
    expect(status).toMatchObject({ reachable: true, healthStatus: "ok", tokenValid: true, projectCount: 1 });
    const paths = board.requests.map((r) => `${r.method} ${r.path}`);
    expect(paths).toContain("GET /healthz");
    expect(paths).toContain("GET /api/projects");
  });

  test("a revoked token reports tokenValid false and clears via onAuthError without leaking", async () => {
    let cleared = false;
    const status = await client(OTHER_TOKEN, () => {
      cleared = true;
    }).status();
    expect(status.tokenValid).toBe(false);
    expect(status.healthStatus).toBe("ok");
    expect(status.error ?? "").not.toContain(OTHER_TOKEN);
    expect(cleared).toBe(true);
  });
});

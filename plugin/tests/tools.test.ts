import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createBoardClientResolver } from "../src/board-client.ts";
import { SessionCredentialCache, createPromptHook } from "../src/prompt.ts";
import { createBoardTools } from "../src/tools.ts";
import { OTHER_TOKEN, ROTATED_TOKEN, VALID_TOKEN, startFakeBoard, type FakeBoard } from "./fake-board.ts";

let board: FakeBoard;
let cache: SessionCredentialCache;

beforeEach(() => {
  board = startFakeBoard();
  cache = new SessionCredentialCache();
  cache.observePrompt("ses-1", `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${board.url}`);
});

afterEach(() => {
  board.stop();
});

function setupTools(loadMessages?: (sessionID: string) => Promise<unknown[]>) {
  const resolver = createBoardClientResolver({ cache, loadMessages });
  const tools = createBoardTools(resolver);
  const byName = new Map(tools.map((t) => [t.name, t]));
  return { tools, byName };
}

const ctx = { sessionID: "ses-1" };

function jsonContent(result: { content: string }): unknown {
  expect(typeof result.content).toBe("string");
  return JSON.parse(result.content);
}

describe("createBoardTools", () => {
  test("registers exactly the thin-client tool surface", () => {
    const { tools } = setupTools();
    expect(tools.map((t) => t.name).sort()).toEqual(
      [
        "board_assign_card",
        "board_comment_card",
        "board_create_card",
        "board_create_link",
        "board_delete_link",
        "board_download_attachment",
        "board_get_card",
        "board_list_attachments",
        "board_list_cards",
        "board_list_links",
        "board_move_card",
        "board_report_workflow_command",
        "board_review_verdict",
        "board_run_host_operation",
        "board_run_workflow_command",
        "board_status",
        "board_update_card",
        "board_upload_attachment",
        "board_wait",
      ].sort(),
    );
    for (const tool of tools) {
      expect(tool.description.length).toBeGreaterThan(10);
      expect(tool.input).toBeObject();
    }
  });

  test("board_list_cards hits projects+board and returns flattened cards", async () => {
    const { byName } = setupTools();
    const cards = jsonContent(await byName.get("board_list_cards")!.execute({ list_kind: "in-progress" }, ctx)) as { id: string }[];
    expect(cards.map((c) => c.id)).toEqual(["card-1"]);
  });

  test("board_get_card, board_create_card, board_update_card, board_move_card use the CLI payloads", async () => {
    const { byName } = setupTools();

    const got = jsonContent(await byName.get("board_get_card")!.execute({ card_id: "card-2" }, ctx)) as { id: string };
    expect(got.id).toBe("card-2");

    await byName.get("board_create_card")!.execute({ title: "New", list_kind: "backlog", labels: ["x"] }, ctx);
    const create = board.requests.find((r) => r.method === "POST" && r.path === "/api/cards");
    expect(create?.body).toMatchObject({ project_id: "proj-1", title: "New", list_kind: "backlog", labels: ["x"] });

    await byName.get("board_update_card")!.execute({ card_id: "card-1", priority: "low" }, ctx);
    const patch = board.requests.filter((r) => r.method === "PATCH").at(-1);
    expect(patch?.path).toBe("/api/cards/card-1");
    expect(patch?.body).toEqual({ priority: "low" });

    await byName.get("board_move_card")!.execute({ card_id: "card-1", list_kind: "review" }, ctx);
    const moved = board.requests.filter((r) => r.method === "PATCH").at(-1);
    expect(moved?.body).toEqual({ list_kind: "review" });
  });

  test("board_comment_card and board_assign_card mirror the CLI", async () => {
    const { byName } = setupTools();
    await byName.get("board_comment_card")!.execute({ card_id: "card-1", body: "Outcome: tested" }, ctx);
    expect(board.requests.find((r) => r.path.endsWith("/comments"))?.body).toEqual({ body: "Outcome: tested" });

    await byName.get("board_assign_card")!.execute({ card_id: "card-1", agent_slug: "reviewer" }, ctx);
    expect(board.requests.filter((r) => r.method === "PATCH").at(-1)?.body).toEqual({ pinned_agent_id: "agent-111" });
  });

  test("board_review_verdict posts verdict+feedback to the review-verdict endpoint with the Bearer token", async () => {
    const { byName } = setupTools();
    const tool = byName.get("board_review_verdict");
    expect(tool).toBeDefined();
    const result = jsonContent(
      await tool!.execute({ card_id: "card-3", verdict: "approve", feedback: "Ship it" }, ctx),
    ) as { recorded?: unknown; card_id?: unknown; verdict?: unknown; feedback?: unknown };
    expect(result.card_id).toBe("card-3");
    expect(result.verdict).toBe("approve");
    expect(result.feedback).toBe("Ship it");

    const posted = board.requests.find(
      (r) => r.method === "POST" && r.path === "/api/cards/card-3/review-verdict",
    );
    expect(posted).toBeDefined();
    expect(posted?.auth).toBe(`Bearer ${VALID_TOKEN}`);
    expect(posted?.body).toEqual({ verdict: "approve", feedback: "Ship it" });
  });

  test("board_list_links GETs the card's links with the Bearer token and returns JSON", async () => {
    const { byName } = setupTools();
    const tool = byName.get("board_list_links");
    expect(tool).toBeDefined();
    expect([...((tool!.input.required as string[] | undefined) ?? [])].sort()).toEqual(["card_id"]);

    const raw = await tool!.execute({ card_id: "card-1" }, ctx);
    const result = jsonContent(raw) as {
      card_id?: unknown;
      links?: Record<string, unknown>[];
    };
    expect(raw.content).not.toContain(VALID_TOKEN);
    expect(result.card_id).toBe("card-1");
    expect(result.links).toHaveLength(1);
    expect(result.links![0]).toMatchObject({
      id: "link-1",
      relation: "blocks",
      direction: "outgoing",
      card_id: "card-2",
      ticket_key: "PROJ-2",
      title: "Ready card",
      list_kind: "ready",
      list_name: "Ready",
      status: "ready",
      missing: false,
    });

    const get = board.requests.find(
      (r) => r.method === "GET" && r.path === "/api/cards/card-1/links",
    );
    expect(get).toBeDefined();
    expect(get?.auth).toBe(`Bearer ${VALID_TOKEN}`);
  });

  test("board_create_link POSTs {relation, target} with the Bearer token and returns {link, links}", async () => {
    const { byName } = setupTools();
    const tool = byName.get("board_create_link");
    expect(tool).toBeDefined();
    expect([...((tool!.input.required as string[] | undefined) ?? [])].sort()).toEqual([
      "card_id",
      "relation",
      "target",
    ]);

    const raw = await tool!.execute(
      { card_id: "card-1", target: "card-3", relation: "related to" },
      ctx,
    );
    expect(raw.content).not.toContain(VALID_TOKEN);
    const result = jsonContent(raw) as {
      link?: Record<string, unknown>;
      links?: Record<string, unknown>[];
    };
    expect(result.link).toMatchObject({
      relation: "related to",
      direction: "outgoing",
      card_id: "card-3",
      ticket_key: "PROJ-3",
      title: "Review card",
      list_kind: "review",
      list_name: "Review",
      status: "review",
      missing: false,
    });
    expect(typeof result.link!.id).toBe("string");
    expect((result.link!.id as string).length).toBeGreaterThan(0);
    expect(result.links).toHaveLength(2);
    expect(result.links!.some((l) => l.id === result.link!.id)).toBe(true);

    const posted = board.requests.find(
      (r) => r.method === "POST" && r.path === "/api/cards/card-1/links",
    );
    expect(posted).toBeDefined();
    expect(posted?.auth).toBe(`Bearer ${VALID_TOKEN}`);
    expect(posted?.body).toEqual({ relation: "related to", target: "card-3" });
  });

  test("board_create_link passes a ticket-key target through verbatim to the board", async () => {
    const { byName } = setupTools();
    const tool = byName.get("board_create_link");
    expect(tool).toBeDefined();

    const result = jsonContent(
      await tool!.execute({ card_id: "card-2", target: "proj-3", relation: "depends on" }, ctx),
    ) as { link?: Record<string, unknown> };
    expect(result.link).toMatchObject({
      relation: "depends on",
      direction: "outgoing",
      card_id: "card-3",
      ticket_key: "PROJ-3",
      missing: false,
    });

    const posted = board.requests.find(
      (r) => r.method === "POST" && r.path === "/api/cards/card-2/links",
    );
    expect(posted?.auth).toBe(`Bearer ${VALID_TOKEN}`);
    expect(posted?.body).toEqual({ relation: "depends on", target: "proj-3" });
  });

  test("board_delete_link DELETEs the link with the Bearer token and returns {deleted, links}", async () => {
    const { byName } = setupTools();
    const tool = byName.get("board_delete_link");
    expect(tool).toBeDefined();
    expect([...((tool!.input.required as string[] | undefined) ?? [])].sort()).toEqual([
      "card_id",
      "link_id",
    ]);

    const raw = await tool!.execute({ card_id: "card-1", link_id: "link-1" }, ctx);
    expect(raw.content).not.toContain(VALID_TOKEN);
    const result = jsonContent(raw) as { deleted?: unknown; links?: unknown[] };
    expect(result.deleted).toBe(true);
    expect(result.links).toEqual([]);

    const deleted = board.requests.find(
      (r) => r.method === "DELETE" && r.path === "/api/cards/card-1/links/link-1",
    );
    expect(deleted).toBeDefined();
    expect(deleted?.auth).toBe(`Bearer ${VALID_TOKEN}`);

    // The deletion is visible through the list tool as well.
    const listTool = byName.get("board_list_links");
    expect(listTool).toBeDefined();
    const listed = jsonContent(await listTool!.execute({ card_id: "card-1" }, ctx)) as {
      links?: unknown[];
    };
    expect(listed.links).toEqual([]);
  });

  test("board_delete_link can delete via the incoming (target) card", async () => {
    const { byName } = setupTools();
    const tool = byName.get("board_delete_link");
    expect(tool).toBeDefined();

    const result = jsonContent(await tool!.execute({ card_id: "card-2", link_id: "link-1" }, ctx)) as {
      deleted?: unknown;
      links?: unknown[];
    };
    expect(result.deleted).toBe(true);
    expect(result.links).toEqual([]);

    const deleted = board.requests.find(
      (r) => r.method === "DELETE" && r.path === "/api/cards/card-2/links/link-1",
    );
    expect(deleted?.auth).toBe(`Bearer ${VALID_TOKEN}`);
  });

  test("link tools reject empty/whitespace required fields without issuing a request", async () => {
    const { byName } = setupTools();
    const listLinks = byName.get("board_list_links");
    const createLink = byName.get("board_create_link");
    const deleteLink = byName.get("board_delete_link");
    expect(listLinks).toBeDefined();
    expect(createLink).toBeDefined();
    expect(deleteLink).toBeDefined();

    // board_list_links: card_id required.
    await expect(listLinks!.execute({}, ctx)).rejects.toThrow(/card_id is required/);
    await expect(listLinks!.execute({ card_id: "   " }, ctx)).rejects.toThrow(/card_id is required/);

    // board_create_link: card_id, target and relation all required/non-empty.
    await expect(
      createLink!.execute({ target: "card-2", relation: "blocks" }, ctx),
    ).rejects.toThrow(/card_id is required/);
    await expect(
      createLink!.execute({ card_id: "  ", target: "card-2", relation: "blocks" }, ctx),
    ).rejects.toThrow(/card_id is required/);
    await expect(
      createLink!.execute({ card_id: "card-1", relation: "blocks" }, ctx),
    ).rejects.toThrow(/target is required/);
    await expect(
      createLink!.execute({ card_id: "card-1", target: " ", relation: "blocks" }, ctx),
    ).rejects.toThrow(/target is required/);
    await expect(
      createLink!.execute({ card_id: "card-1", target: "card-2" }, ctx),
    ).rejects.toThrow(/relation is required/);
    await expect(
      createLink!.execute({ card_id: "card-1", target: "card-2", relation: "  " }, ctx),
    ).rejects.toThrow(/relation is required/);

    // board_delete_link: card_id and link_id required.
    await expect(deleteLink!.execute({ link_id: "link-1" }, ctx)).rejects.toThrow(
      /card_id is required/,
    );
    await expect(
      deleteLink!.execute({ card_id: "card-1" }, ctx),
    ).rejects.toThrow(/link_id is required/);
    await expect(
      deleteLink!.execute({ card_id: "card-1", link_id: "  " }, ctx),
    ).rejects.toThrow(/link_id is required/);

    expect(board.requests).toHaveLength(0);
  });

  test("link tools use the rotated dispatch token like other card tools (no token from the caller)", async () => {
    const hook = createPromptHook(cache);
    await hook({ sessionID: "ses-1", prompt: { text: `BOARD_TOKEN=${ROTATED_TOKEN} BOARD_URL=${board.url}` } });
    board.setValidToken(ROTATED_TOKEN);
    const { byName } = setupTools();
    const tool = byName.get("board_create_link");
    expect(tool).toBeDefined();

    // A caller-supplied token field must not override the session token:
    // the tool sends only {relation, target} and the cached dispatch token.
    await tool!.execute(
      { card_id: "card-1", target: "card-4", relation: "follow-up of", token: OTHER_TOKEN },
      ctx,
    );
    const posted = board.requests.find(
      (r) => r.method === "POST" && r.path === "/api/cards/card-1/links",
    );
    expect(posted?.auth).toBe(`Bearer ${ROTATED_TOKEN}`);
    expect(posted?.body).toEqual({ relation: "follow-up of", target: "card-4" });
  });

  test("link tool server errors are redacted and never leak the token", async () => {
    const { byName } = setupTools();
    const tool = byName.get("board_list_links");
    expect(tool).toBeDefined();
    const err = (await tool!.execute({ card_id: "leaky-card" }, ctx).catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/500/);
    expect(err.message).not.toContain(VALID_TOKEN);
  });

  test("board_status reports health and validity as JSON without the token", async () => {
    const { byName } = setupTools();
    const result = await byName.get("board_status")!.execute({}, ctx);
    const status = jsonContent(result) as { tokenValid: boolean; healthStatus: string };
    expect(status.tokenValid).toBe(true);
    expect(status.healthStatus).toBe("ok");
    expect(result.content).not.toContain(VALID_TOKEN);
  });

  test("on 401 the cache is cleared and the error reports expired/revoked without leaking", async () => {
    board.setValidToken(ROTATED_TOKEN); // cached VALID_TOKEN is now revoked
    const { byName } = setupTools();
    const err = (await byName
      .get("board_get_card")!
      .execute({ card_id: "card-1" }, ctx)
      .catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/expired or revoked/);
    expect(err.message).not.toContain(VALID_TOKEN);
    expect(cache.get("ses-1")).toBeUndefined();

    const before = board.requests.length;
    const err2 = (await byName
      .get("board_get_card")!
      .execute({ card_id: "card-1" }, ctx)
      .catch((e: unknown) => e)) as Error;
    expect(err2.message).toMatch(/no board credentials/);
    expect(board.requests.length).toBe(before);
  });

  test("a tool call with no cached credentials scans recent session messages once", async () => {
    cache.clear("ses-1");
    let scans = 0;
    const { byName } = setupTools(async () => {
      scans += 1;
      return [{ type: "user", text: `dispatch BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${board.url}` }];
    });
    const got = jsonContent(await byName.get("board_get_card")!.execute({ card_id: "card-3" }, ctx)) as { id: string };
    expect(got.id).toBe("card-3");
    expect(scans).toBe(1);
    // Second call hits the cache, no rescan.
    await byName.get("board_get_card")!.execute({ card_id: "card-3" }, ctx);
    expect(scans).toBe(1);
  });

  test("prompt rotation replaces the token used by later calls", async () => {
    const hook = createPromptHook(cache);
    await hook({ sessionID: "ses-1", prompt: { text: `BOARD_TOKEN=${ROTATED_TOKEN} BOARD_URL=${board.url}` } });
    board.setValidToken(ROTATED_TOKEN);
    const { byName } = setupTools();
    const got = jsonContent(await byName.get("board_get_card")!.execute({ card_id: "card-1" }, ctx)) as { id: string };
    expect(got.id).toBe("card-1");
    expect(board.requests.at(-1)?.auth).toBe(`Bearer ${ROTATED_TOKEN}`);
  });

  test("missing credentials fail before any HTTP request", async () => {
    cache.clear("ses-1");
    const { byName } = setupTools();
    await expect(byName.get("board_list_cards")!.execute({}, ctx)).rejects.toThrow(/no board credentials/);
    expect(board.requests).toHaveLength(0);
  });
});

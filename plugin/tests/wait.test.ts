import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { BoardClient, createBoardClientResolver } from "../src/board-client.ts";
import { SessionCredentialCache } from "../src/prompt.ts";
import { createBoardTools } from "../src/tools.ts";
import { ROTATED_TOKEN, VALID_TOKEN, startFakeBoard, type FakeBoard } from "./fake-board.ts";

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

function client(token: string = VALID_TOKEN): BoardClient {
  return new BoardClient({ url: board.url, token });
}

function setupTools() {
  const resolver = createBoardClientResolver({ cache });
  return new Map(createBoardTools(resolver).map((t) => [t.name, t]));
}

const ctx = { sessionID: "ses-1" };

function jsonContent(result: { content: string }): unknown {
  return JSON.parse(result.content);
}

describe("BoardClient.waitForCard", () => {
  test("returns the terminal list as a structured CLI-compatible outcome", async () => {
    const review = await client().waitForCard("card-3", { timeoutSeconds: 1, intervalSeconds: 0.01 });
    expect(review).toMatchObject({ outcome: "review", exitCode: 0, lastListKind: "review" });
    expect((review.card as { id: string }).id).toBe("card-3");

    const done = await client().waitForCard("card-4", { timeoutSeconds: 1, intervalSeconds: 0.01 });
    expect(done).toMatchObject({ outcome: "done", exitCode: 2 });

    const blocked = await client().waitForCard("card-5", { timeoutSeconds: 1, intervalSeconds: 0.01 });
    expect(blocked).toMatchObject({ outcome: "blocked", exitCode: 3 });
  });

  test("polls in_progress cards until they reach a terminal list", async () => {
    board.setOnCardGet((cardId, count) => {
      if (cardId === "card-1" && count === 2) board.setCardKind("card-1", "review");
    });
    const result = await client().waitForCard("card-1", { timeoutSeconds: 1, intervalSeconds: 0.005 });
    expect(result).toMatchObject({ outcome: "review", exitCode: 0 });
    expect(board.requests.filter((r) => r.path === "/api/cards/card-1")).toHaveLength(2);
  });

  test("falls back to the project board when GET card omits list_kind", async () => {
    board.setCardKind("card-3", undefined);
    const result = await client().waitForCard("card-3", { timeoutSeconds: 1, intervalSeconds: 0.005 });
    expect(result).toMatchObject({ outcome: "review", exitCode: 0, lastListKind: "review" });
    expect(result.card).toMatchObject({ id: "card-3", list_kind: "review" });
    expect(board.requests.map((r) => `${r.method} ${r.path}`)).toContain("GET /api/projects/proj-1/board");
  });

  test("bounded timeout returns 124 with the last card", async () => {
    const result = await client().waitForCard("card-1", { timeoutSeconds: 0.02, intervalSeconds: 0.005 });
    expect(result).toMatchObject({ outcome: "timeout", exitCode: 124, lastListKind: "in_progress" });
    expect((result.card as { id: string }).id).toBe("card-1");
    expect(board.requests.length).toBeGreaterThan(0);
  });

  test("a pre-aborted signal fails before any request", async () => {
    const controller = new AbortController();
    controller.abort();
    const err = (await client()
      .waitForCard("card-1", { timeoutSeconds: 1, signal: controller.signal })
      .catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/aborted/);
    expect(board.requests).toHaveLength(0);
  });

  test("aborting during a poll sleep settles promptly", async () => {
    const controller = new AbortController();
    const started = Date.now();
    setTimeout(() => controller.abort(), 20);
    const err = (await client()
      .waitForCard("card-1", { timeoutSeconds: 5, intervalSeconds: 2, signal: controller.signal })
      .catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/aborted/);
    expect(Date.now() - started).toBeLessThan(1000);
  });

  test("rejects invalid timeouts and reports revoked tokens without leaking", async () => {
    await expect(client().waitForCard("card-1", { timeoutSeconds: -1 })).rejects.toThrow(/timeout/i);

    board.setValidToken(ROTATED_TOKEN);
    const err = (await client(VALID_TOKEN)
      .waitForCard("card-1", { timeoutSeconds: 0.02, intervalSeconds: 0.005 })
      .catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/expired or revoked/);
    expect(err.message).not.toContain(VALID_TOKEN);
  });
});

describe("board_wait tool", () => {
  test("returns review/done/blocked as structured results with CLI exit codes", async () => {
    const tools = setupTools();
    const review = jsonContent(await tools.get("board_wait")!.execute({ card_id: "card-3" }, ctx)) as {
      outcome: string;
      exit_code: number;
      card: { id: string };
    };
    expect(review.outcome).toBe("review");
    expect(review.exit_code).toBe(0);
    expect(review.card.id).toBe("card-3");

    const done = jsonContent(await tools.get("board_wait")!.execute({ card_id: "card-4" }, ctx)) as {
      outcome: string;
      exit_code: number;
    };
    expect(done.outcome).toBe("done");
    expect(done.exit_code).toBe(2);

    const blocked = jsonContent(await tools.get("board_wait")!.execute({ card_id: "card-5" }, ctx)) as {
      outcome: string;
      exit_code: number;
    };
    expect(blocked.outcome).toBe("blocked");
    expect(blocked.exit_code).toBe(3);
  });

  test("surfaces timeout as exit code 124 without throwing", async () => {
    const tools = setupTools();
    const timeout = jsonContent(
      await tools.get("board_wait")!.execute(
        { card_id: "card-1", timeout_seconds: 0.02, interval_seconds: 0.005 },
        ctx,
      ),
    ) as { outcome: string; exit_code: number; card: { id: string } };
    expect(timeout.outcome).toBe("timeout");
    expect(timeout.exit_code).toBe(124);
    expect(timeout.card.id).toBe("card-1");
  });
});

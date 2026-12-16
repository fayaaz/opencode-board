import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createBoardClientResolver } from "../src/board-client.ts";
import { createBoardCommand } from "../src/commands.ts";
import { SessionCredentialCache } from "../src/prompt.ts";
import { BOARD_SKILL_CONTENT, addBoardSkill, createBoardSkill } from "../src/skill.ts";
import { VALID_TOKEN, startFakeBoard, type FakeBoard } from "./fake-board.ts";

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

describe("/board command", () => {
  function setup() {
    const resolver = createBoardClientResolver({ cache });
    const prompts: Record<string, unknown>[] = [];
    const promptSession = async (input: Record<string, unknown>) => {
      prompts.push(input);
    };
    const command = createBoardCommand(resolver, promptSession);
    return { command, prompts };
  }

  test("is read-only: lists cards into a follow-up prompt, filtered by the argument", async () => {
    const { command, prompts } = setup();
    expect(command.name).toBe("board");
    await command.execute({ sessionID: "ses-1", prompt: { text: "in-progress" }, delivery: "steer" });

    expect(prompts).toHaveLength(1);
    const text = String(prompts[0].text);
    expect(text).toContain("In flight card");
    expect(text).not.toContain("Ready card");
    expect(prompts[0].sessionID).toBe("ses-1");
    expect(prompts[0].delivery).toBe("steer");
    expect(text).not.toContain(VALID_TOKEN);
    // Read-only: only GETs reached the board.
    expect(board.requests.every((r) => r.method === "GET")).toBe(true);
  });

  test("with no argument it summarizes the whole board", async () => {
    const { command, prompts } = setup();
    await command.execute({ sessionID: "ses-1", prompt: { text: "" }, delivery: "queue" });
    const text = String(prompts[0].text);
    expect(text).toContain("In flight card");
    expect(text).toContain("Ready card");
    expect(text).toContain("Review card");
  });

  test("the definition registers through a ctx.command.transform-style editor", () => {
    const { command } = setup();
    const added: { name: string }[] = [];
    const editor = {
      add: (d: { name: string }) => {
        added.push(d);
      },
    };
    editor.add(command);
    expect(added.map((d) => d.name)).toEqual(["board"]);
  });

  test("auth failure is reported in the prompt without leaking the token", async () => {
    board.setValidToken("b".repeat(64));
    const { command, prompts } = setup();
    await command.execute({ sessionID: "ses-1", prompt: { text: "" }, delivery: "steer" });
    const text = String(prompts[0].text);
    expect(text).toMatch(/expired or revoked/);
    expect(text).not.toContain(VALID_TOKEN);
    expect(cache.get("ses-1")).toBeUndefined();
  });
});

describe("embedded skill", () => {
  test("createBoardSkill builds an autoinvoke skill under the location", () => {
    const skill = createBoardSkill("/workspace/project");
    expect(skill.id).toBe("opencode-board");
    expect(String(skill.name)).toContain("Board");
    expect(skill.autoinvoke).toBe(true);
    expect(String(skill.path)).toContain("/workspace/project");
    expect(String(skill.path)).toContain("SKILL.md");
    expect(skill.content).toBe(BOARD_SKILL_CONTENT);
  });

  test("content covers lifecycle, comment-before-Done, the Review gate, and CLI fallback", () => {
    const content = BOARD_SKILL_CONTENT.toLowerCase();
    expect(content).toContain("comment");
    expect(content).toContain("before");
    expect(content).toContain("done");
    expect(content).toContain("review");
    expect(content).toContain("board wait");
    expect(content).toContain("board_*");
    expect(content).toContain("backlog");
    expect(content).toContain("ready");
    expect(content).toContain("in_progress");
    expect(content).toContain("board_upload_attachment");
    expect(content).toContain("board_download_attachment");
    expect(content).toContain("board_wait");
    expect(content).toContain("session's working");
  });

  test("content mentions the card link tools", () => {
    expect(BOARD_SKILL_CONTENT).toContain("board_list_links");
    expect(BOARD_SKILL_CONTENT).toContain("board_create_link");
    expect(BOARD_SKILL_CONTENT).toContain("board_delete_link");
  });

  test("content mentions the reviewer verdict tool and CLI", () => {
    expect(BOARD_SKILL_CONTENT).toContain("board_review_verdict");
    expect(BOARD_SKILL_CONTENT).toContain("review-verdict");
  });

  test("addBoardSkill registers via the skill editor", () => {
    const added: unknown[] = [];
    addBoardSkill(
      {
        add: (skill: unknown) => {
          added.push(skill);
        },
      },
      createBoardSkill("/workspace"),
    );
    expect(added).toHaveLength(1);
    expect(added[0]).toMatchObject({ id: "opencode-board", autoinvoke: true });
  });
});

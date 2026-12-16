import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  BoardClient,
  createBoardClientResolver,
  imageContentTypeForPath,
  sniffImageContentType,
} from "../src/board-client.ts";
import { SessionCredentialCache } from "../src/prompt.ts";
import { createBoardTools } from "../src/tools.ts";
import { VALID_TOKEN, startFakeBoard, type FakeBoard } from "./fake-board.ts";

const PNG = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x00]);
const JPEG = new Uint8Array([0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46]);
const GIF = new Uint8Array([0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00]);
const WEBP = new Uint8Array([0x52, 0x49, 0x46, 0x46, 0x04, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50]);

let board: FakeBoard;
let cache: SessionCredentialCache;
let worktree: string;

beforeEach(async () => {
  board = startFakeBoard();
  cache = new SessionCredentialCache();
  cache.observePrompt("ses-1", `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${board.url}`);
  worktree = await mkdtemp(join(tmpdir(), "board-plugin-attachments-"));
});

afterEach(async () => {
  board.stop();
  await rm(worktree, { recursive: true, force: true });
});

function setupTools(resolveSessionDirectory?: (sessionID: string) => Promise<string | undefined>) {
  const resolver = createBoardClientResolver({ cache });
  const tools = createBoardTools(resolver, { resolveSessionDirectory });
  return new Map(tools.map((t) => [t.name, t]));
}

const ctx = { sessionID: "ses-1" };

function jsonContent(result: { content: string }): unknown {
  return JSON.parse(result.content);
}

describe("attachment helpers", () => {
  test("sniff images by magic bytes and map image extensions", () => {
    expect(sniffImageContentType(PNG)).toBe("image/png");
    expect(sniffImageContentType(JPEG)).toBe("image/jpeg");
    expect(sniffImageContentType(GIF)).toBe("image/gif");
    expect(sniffImageContentType(WEBP)).toBe("image/webp");
    expect(sniffImageContentType(new TextEncoder().encode("not an image"))).toBeUndefined();

    expect(imageContentTypeForPath("shot.PNG")).toBe("image/png");
    expect(imageContentTypeForPath("photo.jpeg")).toBe("image/jpeg");
    expect(imageContentTypeForPath("anim.gif")).toBe("image/gif");
    expect(imageContentTypeForPath("pic.webp")).toBe("image/webp");
    expect(imageContentTypeForPath("notes.txt")).toBeUndefined();
  });
});

describe("BoardClient attachment routes", () => {
  test("uploadAttachment posts the CLI JSON payload, list and download use the metadata routes", async () => {
    const client = new BoardClient({ url: board.url, token: VALID_TOKEN });
    const uploaded = (await client.uploadAttachment("card-1", {
      filename: "shot.png",
      contentType: "image/png",
      data: PNG,
    })) as { id: string; filename: string };
    expect(uploaded.filename).toBe("shot.png");

    const post = board.requests.find((r) => r.method === "POST" && r.path === "/api/cards/card-1/attachments");
    expect(post?.body).toMatchObject({
      filename: "shot.png",
      content_type: "image/png",
      data_base64: Buffer.from(PNG).toString("base64"),
    });

    const listed = (await client.listAttachments("card-1")) as { id: string }[];
    expect(listed.map((a) => a.id)).toEqual([uploaded.id]);

    const downloaded = await client.downloadAttachment("card-1", uploaded.id);
    expect(downloaded.contentType).toBe("image/png");
    expect([...downloaded.data]).toEqual([...PNG]);
  });

  test("download errors are token-redacted", async () => {
    const client = new BoardClient({ url: board.url, token: VALID_TOKEN });
    const err = (await client.downloadAttachment("card-1", "leaky-att").catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/500/);
    expect(err.message).not.toContain(VALID_TOKEN);
  });
});

describe("board attachment tools", () => {
  test("board_list_attachments returns the card's metadata JSON", async () => {
    board.addAttachment("card-1", { id: "att-1", filename: "a.png", content_type: "image/png", data: PNG });
    const tools = setupTools(async () => worktree);
    const listed = jsonContent(await tools.get("board_list_attachments")!.execute({ card_id: "card-1" }, ctx)) as {
      id: string;
    }[];
    expect(listed.map((a) => a.id)).toEqual(["att-1"]);
    expect(board.requests.at(-1)).toMatchObject({ method: "GET", path: "/api/cards/card-1/attachments" });
  });

  test("board_upload_attachment resolves relative paths against the session working directory", async () => {
    await writeFile(join(worktree, "screenshot.png"), PNG);
    const tools = setupTools(async (sessionID) => {
      expect(sessionID).toBe("ses-1");
      return worktree;
    });
    const uploaded = jsonContent(
      await tools.get("board_upload_attachment")!.execute({ card_id: "card-1", path: "screenshot.png" }, ctx),
    ) as { id: string; filename: string; size_bytes: number };

    expect(uploaded.filename).toBe("screenshot.png");
    expect(uploaded.size_bytes).toBe(PNG.byteLength);
    const post = board.requests.find((r) => r.method === "POST" && r.path === "/api/cards/card-1/attachments");
    expect(post?.body).toMatchObject({
      filename: "screenshot.png",
      content_type: "image/png",
      data_base64: Buffer.from(PNG).toString("base64"),
    });
  });

  test("absolute upload paths never consult the session directory", async () => {
    const absolute = join(worktree, "absolute.png");
    await writeFile(absolute, PNG);
    const tools = setupTools(async () => {
      throw new Error("must not resolve the session directory for an absolute path");
    });
    const uploaded = jsonContent(
      await tools.get("board_upload_attachment")!.execute({ card_id: "card-1", path: absolute }, ctx),
    ) as { filename: string };
    expect(uploaded.filename).toBe("absolute.png");
  });

  test("relative paths fail clearly when the session directory cannot be resolved", async () => {
    await writeFile(join(worktree, "screenshot.png"), PNG);
    const tools = setupTools(async () => undefined);
    const err = (await tools
      .get("board_upload_attachment")!
      .execute({ card_id: "card-1", path: "screenshot.png" }, ctx)
      .catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/working directory/i);
    expect(board.requests).toHaveLength(0);
  });

  test("relative upload and download surface an actionable working-directory error when the session lookup rejects", async () => {
    await writeFile(join(worktree, "screenshot.png"), PNG);
    board.addAttachment("card-1", { id: "att-1", filename: "user.png", content_type: "image/png", data: PNG });
    const tools = setupTools(async () => {
      throw new Error("session lookup failed");
    });

    const uploadErr = (await tools
      .get("board_upload_attachment")!
      .execute({ card_id: "card-1", path: "screenshot.png" }, ctx)
      .catch((e: unknown) => e)) as Error;
    expect(uploadErr.message).toMatch(/working directory/i);
    expect(uploadErr.message).not.toContain(VALID_TOKEN);
    expect(board.requests).toHaveLength(0);

    const downloadErr = (await tools
      .get("board_download_attachment")!
      .execute({ card_id: "card-1", attachment_id: "att-1", path: "downloaded/user.png" }, ctx)
      .catch((e: unknown) => e)) as Error;
    expect(downloadErr.message).toMatch(/working directory/i);
    expect(downloadErr.message).not.toContain(VALID_TOKEN);
    expect(board.requests).toHaveLength(0);
  });

  test("upload validates images client-side before any request", async () => {
    await writeFile(join(worktree, "notes.txt"), PNG);
    await writeFile(join(worktree, "mismatch.png"), JPEG);
    await writeFile(join(worktree, "empty.png"), new Uint8Array());
    const tools = setupTools(async () => worktree);

    const upload = (path: string) =>
      tools.get("board_upload_attachment")!.execute({ card_id: "card-1", path }, ctx).catch((e: unknown) => e) as Promise<Error>;

    expect((await upload("notes.txt")).message).toMatch(/PNG, JPEG, GIF and WebP/);
    expect((await upload("mismatch.png")).message).toMatch(/does not match/);
    expect((await upload("empty.png")).message).toMatch(/empty/);
    expect(board.requests).toHaveLength(0);
  });

  test("upload server errors never leak the token", async () => {
    const absolute = join(worktree, "leaky.png");
    await writeFile(absolute, PNG);
    const tools = setupTools(async () => worktree);
    const err = (await tools
      .get("board_upload_attachment")!
      .execute({ card_id: "leaky-card", path: absolute }, ctx)
      .catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/500/);
    expect(err.message).not.toContain(VALID_TOKEN);
  });

  test("board_download_attachment writes relative paths into the session working directory", async () => {
    board.addAttachment("card-1", { id: "att-1", filename: "user.png", content_type: "image/png", data: PNG });
    const tools = setupTools(async () => worktree);
    const result = jsonContent(
      await tools.get("board_download_attachment")!.execute(
        { card_id: "card-1", attachment_id: "att-1", path: "downloaded/user.png" },
        ctx,
      ),
    ) as { path: string; size_bytes: number; content_type: string };

    expect(result.path).toBe(join(worktree, "downloaded/user.png"));
    expect(result.size_bytes).toBe(PNG.byteLength);
    expect(result.content_type).toBe("image/png");
    expect([...new Uint8Array(await readFile(result.path))]).toEqual([...PNG]);
  });

  test("board_download_attachment server errors are token-redacted", async () => {
    const tools = setupTools(async () => worktree);
    const err = (await tools
      .get("board_download_attachment")!
      .execute({ card_id: "card-1", attachment_id: "leaky-att", path: "x.png" }, ctx)
      .catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/500/);
    expect(err.message).not.toContain(VALID_TOKEN);
  });
});

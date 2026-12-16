import { afterEach, describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createBoardClientResolver } from "../src/board-client.ts";
import {
  SessionCredentialCache,
  SessionHostOperationContextCache,
  createPromptHook,
  parseHostOperationContext,
} from "../src/prompt.ts";
import { createBoardTools } from "../src/tools.ts";

interface CallbackRecord {
  path: string;
  auth: string | null;
  body: Record<string, unknown>;
}

function startCallbackServer(): {
  url: string;
  requests: CallbackRecord[];
  stop: () => void;
} {
  const requests: CallbackRecord[] = [];
  const server = Bun.serve({
    port: 0,
    async fetch(req) {
      const url = new URL(req.url);
      const body = (await req.json().catch(() => ({}))) as Record<string, unknown>;
      requests.push({ path: url.pathname, auth: req.headers.get("authorization"), body });
      return new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    },
  });
  return {
    url: `http://127.0.0.1:${server.port}`,
    requests,
    stop: () => server.stop(true),
  };
}

const RUN_TOKEN = "e".repeat(64);

function hostOperationPrompt(
  callbackUrl: string,
  runId: string,
  operation: string,
  params: Record<string, unknown>,
): string {
  const block = {
    kind: "board-host-operation",
    run_id: runId,
    token: RUN_TOKEN,
    url: callbackUrl,
    callback_url: `${callbackUrl}/api/host-operations/${runId}/complete`,
    card_id: "card-1",
    project_id: "proj-1",
    operation,
    params,
    timeout_seconds: 30,
  };
  return `Run the host operation.\n\n\`\`\`board-host-operation\n${JSON.stringify(block)}\n\`\`\`\n`;
}

function git(dir: string, args: string[]): string {
  return execFileSync("git", ["-C", dir, ...args], { encoding: "utf8" }).trim();
}

function newRepo(): string {
  const dir = mkdtempSync(join(tmpdir(), "board-host-op-plugin-"));
  git(dir, ["init", "-q"]);
  return dir;
}

let callback: ReturnType<typeof startCallbackServer>;
afterEach(() => {
  callback?.stop();
});

function setupTools(cache: SessionHostOperationContextCache, sessionID: string) {
  const tools = createBoardTools(createBoardClientResolver({ cache: new SessionCredentialCache() }), {
    resolveHostOperationContext: async (id) => cache.get(id),
  });
  const byName = new Map(tools.map((t) => [t.name, t]));
  return { tool: byName.get("board_run_host_operation")!, sessionID };
}

describe("host operation tools", () => {
  test("parseHostOperationContext extracts the run context and the prompt hook caches it", () => {
    callback = startCallbackServer();
    const text = hostOperationPrompt(callback.url, "run-1", "git", {
      dir: "/tmp",
      args: ["status", "--porcelain"],
    });
    const parsed = parseHostOperationContext(text);
    expect(parsed?.run_id).toBe("run-1");
    expect(parsed?.token).toBe(RUN_TOKEN);
    expect(parsed?.operation).toBe("git");
    expect(parsed?.params.dir).toBe("/tmp");
    expect(parsed?.callback_url).toBe(`${callback.url}/api/host-operations/run-1/complete`);

    const hostCache = new SessionHostOperationContextCache();
    const hook = createPromptHook(
      new SessionCredentialCache(),
      undefined,
      undefined,
      hostCache,
    );
    hook({ sessionID: "ses-host", prompt: { text } });
    expect(hostCache.get("ses-host")?.run_id).toBe("run-1");
  });

  test("board_run_host_operation runs git on the host and posts the authenticated structured callback", async () => {
    callback = startCallbackServer();
    const repo = newRepo();
    const cache = new SessionHostOperationContextCache();
    const hook = createPromptHook(new SessionCredentialCache(), undefined, undefined, cache);
    hook({
      sessionID: "ses-host",
      prompt: {
        text: hostOperationPrompt(callback.url, "run-git", "git", {
          dir: repo,
          args: ["rev-parse", "--git-dir"],
        }),
      },
    });
    const { tool } = setupTools(cache, "ses-host");
    const result = JSON.parse(
      (await tool.execute({ run_id: "run-git" }, { sessionID: "ses-host" })).content,
    );
    expect(result.result.success).toBe(true);
    expect(result.result.output).toContain(".git");
    expect(callback.requests).toHaveLength(1);
    const call = callback.requests[0];
    expect(call.path).toBe("/api/host-operations/run-git/complete");
    expect(call.auth).toBe(`Bearer ${RUN_TOKEN}`);
    expect(call.body).toMatchObject({
      run_id: "run-git",
      card_id: "card-1",
      project_id: "proj-1",
      operation: "git",
      ok: true,
    });
  });

  test("board_run_host_operation rejects a mismatched run id and disallowed git subcommands", async () => {
    callback = startCallbackServer();
    const repo = newRepo();
    const cache = new SessionHostOperationContextCache();
    const hook = createPromptHook(new SessionCredentialCache(), undefined, undefined, cache);
    hook({
      sessionID: "ses-host",
      prompt: {
        text: hostOperationPrompt(callback.url, "run-guarded", "git", {
          dir: repo,
          args: ["push", "origin", "main"],
        }),
      },
    });
    const { tool } = setupTools(cache, "ses-host");
    await expect(tool.execute({ run_id: "wrong" }, { sessionID: "ses-host" })).rejects.toThrow(
      /run_id/,
    );
    const result = JSON.parse(
      (await tool.execute({ run_id: "run-guarded" }, { sessionID: "ses-host" })).content,
    );
    expect(result.ok).toBe(false);
    expect(String(result.error)).toContain("not allowed");
    expect(callback.requests).toHaveLength(1);
    expect(callback.requests[0].body.ok).toBe(false);
  });

  test("board_run_host_operation serves deterministic filesystem operations", async () => {
    callback = startCallbackServer();
    const dir = mkdtempSync(join(tmpdir(), "board-host-op-fs-"));
    const file = join(dir, "note.txt");
    writeFileSync(file, "hello host");
    const cache = new SessionHostOperationContextCache();
    const hook = createPromptHook(new SessionCredentialCache(), undefined, undefined, cache);

    const run = async (runId: string, operation: string, params: Record<string, unknown>) => {
      hook({ sessionID: "ses-fs", prompt: { text: hostOperationPrompt(callback.url, runId, operation, params) } });
      const { tool } = setupTools(cache, "ses-fs");
      return JSON.parse((await tool.execute({ run_id: runId }, { sessionID: "ses-fs" })).content);
    };

    const read = await run("run-read", "fs.read_file", { path: file });
    expect(read.result.ok).toBe(true);
    expect(read.result.content).toBe("hello host");
    const exists = await run("run-exists", "fs.exists", { path: file });
    expect(exists.result.exists).toBe(true);
    const missing = await run("run-missing", "fs.read_file", { path: join(dir, "nope.txt") });
    expect(missing.result.ok).toBe(false);
    expect(String(missing.result.error)).toContain("nope.txt");
    const relative = await run("run-relative", "fs.exists", { path: "relative/path" });
    expect(relative.ok).toBe(false);
    expect(String(relative.error)).toContain("absolute");
  });
});

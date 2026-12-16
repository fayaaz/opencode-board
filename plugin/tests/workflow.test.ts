import { afterEach, describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createBoardClientResolver } from "../src/board-client.ts";
import {
  SessionCredentialCache,
  SessionWorkflowContextCache,
  createPromptHook,
  parseWorkflowContext,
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

const RUN_TOKEN = "d".repeat(64);

function workflowPrompt(callbackUrl: string, runId: string, command: string, cwd: string, env: Record<string, string>): string {
  const block = {
    kind: "workflow-command",
    run_id: runId,
    token: RUN_TOKEN,
    url: callbackUrl,
    callback_url: `${callbackUrl}/api/workflow-commands/${runId}/complete`,
    card_id: "card-1",
    project_id: "proj-1",
    purpose: "pre-worktree",
    command,
    cwd,
    env,
    timeout_seconds: 30,
  };
  return `Run the host workflow command.\n\n\`\`\`board-workflow\n${JSON.stringify(block)}\n\`\`\`\n`;
}

let callback: ReturnType<typeof startCallbackServer>;
afterEach(() => {
  callback?.stop();
});

describe("host workflow command tools", () => {
  test("parseWorkflowContext extracts the one-time run context and hook caches it", async () => {
    callback = startCallbackServer();
    const text = workflowPrompt(callback.url, "run-1", "echo hi", "/tmp", { BOARD_CARD_ID: "card-1" });
    const parsed = parseWorkflowContext(text);
    expect(parsed?.run_id).toBe("run-1");
    expect(parsed?.token).toBe(RUN_TOKEN);
    expect(parsed?.env.BOARD_CARD_ID).toBe("card-1");
    expect(parsed?.callback_url).toBe(`${callback.url}/api/workflow-commands/run-1/complete`);

    const credentialCache = new SessionCredentialCache();
    const workflowCache = new SessionWorkflowContextCache();
    const hook = createPromptHook(credentialCache, undefined, workflowCache);
    hook({ sessionID: "ses-wf", prompt: { text } });
    expect(workflowCache.get("ses-wf")?.run_id).toBe("run-1");
  });

  test("board_run_workflow_command runs the exact command on the host and posts the authenticated callback", async () => {
    callback = startCallbackServer();
    const dir = mkdtempSync(join(tmpdir(), "board-wf-plugin-"));
    const workflowCache = new SessionWorkflowContextCache();
    const hook = createPromptHook(new SessionCredentialCache(), undefined, workflowCache);
    hook({
      sessionID: "ses-wf",
      prompt: {
        text: workflowPrompt(
          callback.url,
          "run-run",
          `printf "$BOARD_CARD_ID" > marker.txt`,
          dir,
          { BOARD_CARD_ID: "card-env" },
        ),
      },
    });
    const tools = createBoardTools(createBoardClientResolver({ cache: new SessionCredentialCache() }), {
      resolveWorkflowContext: async (sessionID) => workflowCache.get(sessionID),
    });
    const byName = new Map(tools.map((t) => [t.name, t]));
    const result = await byName.get("board_run_workflow_command")!.execute({ run_id: "run-run" }, { sessionID: "ses-wf" });
    expect(JSON.parse(result.content).exit_code).toBe(0);
    expect(readFileSync(join(dir, "marker.txt"), "utf8")).toBe("card-env");
    expect(callback.requests).toHaveLength(1);
    const call = callback.requests[0];
    expect(call.path).toBe("/api/workflow-commands/run-run/complete");
    expect(call.auth).toBe(`Bearer ${RUN_TOKEN}`);
    expect(call.body.run_id).toBe("run-run");
    expect(call.body.exit_code).toBe(0);
    expect(call.body.cwd).toBe(dir);
    expect(call.body.command).toBe(`printf "$BOARD_CARD_ID" > marker.txt`);
  });

  test("board_report_workflow_command posts a structured result and rejects a mismatched run id", async () => {
    callback = startCallbackServer();
    const workflowCache = new SessionWorkflowContextCache();
    const hook = createPromptHook(new SessionCredentialCache(), undefined, workflowCache);
    hook({
      sessionID: "ses-wf",
      prompt: { text: workflowPrompt(callback.url, "run-report", "true", "/tmp", {}) },
    });
    const tools = createBoardTools(createBoardClientResolver({ cache: new SessionCredentialCache() }), {
      resolveWorkflowContext: async (sessionID) => workflowCache.get(sessionID),
    });
    const byName = new Map(tools.map((t) => [t.name, t]));
    const report = byName.get("board_report_workflow_command")!;
    await report.execute(
      { run_id: "run-report", exit_code: 7, stdout: "out", stderr: "err", duration_ms: 12, timed_out: false },
      { sessionID: "ses-wf" },
    );
    expect(callback.requests).toHaveLength(1);
    expect(callback.requests[0].body).toMatchObject({
      run_id: "run-report",
      exit_code: 7,
      stdout: "out",
      stderr: "err",
      timed_out: false,
    });
    await expect(report.execute({ run_id: "wrong", exit_code: 0 }, { sessionID: "ses-wf" })).rejects.toThrow(/run_id/);
  });

  test("workflow tools fail closed with an actionable error without a workflow context", async () => {
    const cache = new SessionCredentialCache();
    const tools = createBoardTools(createBoardClientResolver({ cache }), {
      resolveWorkflowContext: async () => undefined,
    });
    const byName = new Map(tools.map((t) => [t.name, t]));
    await expect(
      byName.get("board_run_workflow_command")!.execute({ run_id: "nope" }, { sessionID: "ses-none" }),
    ).rejects.toThrow(/no host workflow command context/);
  });
});

function hostOperationPrompt(
  callbackUrl: string,
  runId: string,
  operation: string,
  args: Record<string, unknown>,
): string {
  const block = {
    kind: "host-operation",
    run_id: runId,
    token: RUN_TOKEN,
    url: callbackUrl,
    callback_url: `${callbackUrl}/api/workflow-commands/${runId}/complete`,
    card_id: "card-1",
    project_id: "proj-1",
    purpose: "landing-host-operation",
    operation,
    args,
    timeout_seconds: 30,
  };
  return `Run the host operation.\n\n\`\`\`board-workflow\n${JSON.stringify(block)}\n\`\`\`\n`;
}

function hostOperationTool(workflowCache: SessionWorkflowContextCache) {
  const cache = new SessionCredentialCache();
  const tools = createBoardTools(createBoardClientResolver({ cache }), {
    resolveWorkflowContext: async (sessionID) => workflowCache.get(sessionID),
  });
  return new Map(tools.map((t) => [t.name, t])).get("board_run_host_operation")!;
}

describe("host operation bridge tool", () => {
  test("parseWorkflowContext accepts host-operation blocks without command/cwd and caches them", async () => {
    callback = startCallbackServer();
    const text = hostOperationPrompt(callback.url, "run-host-parse", "fs_stat", { path: "/tmp/x" });
    const parsed = parseWorkflowContext(text) as any;
    expect(parsed?.kind).toBe("host-operation");
    expect(parsed?.run_id).toBe("run-host-parse");
    expect(parsed?.token).toBe(RUN_TOKEN);
    expect(parsed?.operation).toBe("fs_stat");
    expect(parsed?.args).toEqual({ path: "/tmp/x" });
    expect(parsed?.callback_url).toBe(
      `${callback.url}/api/workflow-commands/run-host-parse/complete`,
    );

    const credentialCache = new SessionCredentialCache();
    const workflowCache = new SessionWorkflowContextCache();
    const hook = createPromptHook(credentialCache, undefined, workflowCache);
    hook({ sessionID: "ses-host", prompt: { text } });
    const cached = workflowCache.get("ses-host") as any;
    expect(cached?.kind).toBe("host-operation");
    expect(cached?.operation).toBe("fs_stat");
    expect(cached?.args).toEqual({ path: "/tmp/x" });
  });

  test("board_run_host_operation executes fs_write_text and posts the authenticated callback", async () => {
    callback = startCallbackServer();
    const dir = mkdtempSync(join(tmpdir(), "board-host-op-write-"));
    const target = join(dir, "nested", "dir", "marker.txt");
    const workflowCache = new SessionWorkflowContextCache();
    const hook = createPromptHook(new SessionCredentialCache(), undefined, workflowCache);
    hook({
      sessionID: "ses-host-write",
      prompt: {
        text: hostOperationPrompt(callback.url, "run-write", "fs_write_text", {
          path: target,
          content: "host-op-content",
        }),
      },
    });
    const tool = hostOperationTool(workflowCache);
    const result = await tool.execute({ run_id: "run-write" }, { sessionID: "ses-host-write" });
    const parsed = JSON.parse(result.content);
    expect(parsed.ok).toBe(true);
    expect(parsed.path).toBe(target);
    expect(readFileSync(target, "utf8")).toBe("host-op-content");
    expect(result.content).not.toContain(RUN_TOKEN);

    expect(callback.requests).toHaveLength(1);
    const call = callback.requests[0];
    expect(call.path).toBe("/api/workflow-commands/run-write/complete");
    expect(call.auth).toBe(`Bearer ${RUN_TOKEN}`);
    expect(call.body).toMatchObject({
      run_id: "run-write",
      card_id: "card-1",
      project_id: "proj-1",
      operation: "fs_write_text",
      args: { path: target, content: "host-op-content" },
      exit_code: 0,
      stdout: "",
      stderr: "",
      timed_out: false,
    });
    expect(typeof call.body.duration_ms).toBe("number");
    expect(call.body.result).toMatchObject({ ok: true, path: target });
  });

  test("board_run_host_operation executes fs_stat and landing_layout locally", async () => {
    callback = startCallbackServer();
    const dir = mkdtempSync(join(tmpdir(), "board-host-op-stat-"));
    const existing = join(dir, "existing.txt");
    writeFileSync(existing, "hello");
    const workflowCache = new SessionWorkflowContextCache();
    const hook = createPromptHook(new SessionCredentialCache(), undefined, workflowCache);
    hook({
      sessionID: "ses-host-stat",
      prompt: {
        text: hostOperationPrompt(callback.url, "run-stat", "fs_stat", { path: existing }),
      },
    });
    const tool = hostOperationTool(workflowCache);
    const statResult = await tool.execute({ run_id: "run-stat" }, { sessionID: "ses-host-stat" });
    expect(JSON.parse(statResult.content)).toEqual({
      ok: true,
      exists: true,
      is_dir: false,
      is_file: true,
    });
    expect(callback.requests).toHaveLength(1);
    expect(callback.requests[0].body).toMatchObject({
      run_id: "run-stat",
      operation: "fs_stat",
      args: { path: existing },
      exit_code: 0,
      result: { ok: true, exists: true, is_dir: false, is_file: true },
    });

    const mainDir = join(dir, "repo");
    const worktree = join(dir, "wt", "task-1");
    hook({
      sessionID: "ses-host-layout",
      prompt: {
        text: hostOperationPrompt(callback.url, "run-layout", "landing_layout", {
          main_dir: mainDir,
          worktree,
          id8: "abcd1234",
        }),
      },
    });
    const layoutResult = await tool.execute({ run_id: "run-layout" }, { sessionID: "ses-host-layout" });
    expect(JSON.parse(layoutResult.content)).toEqual({
      ok: true,
      landing_dir: join(dir, ".board-landings", "repo-abcd1234"),
      local_landing: join(mainDir, ".opencode", "landing.md"),
      main_agents: join(mainDir, "AGENTS.md"),
      worktree_agents: join(worktree, "AGENTS.md"),
      releasing_docs: join(mainDir, "docs", "releasing.md"),
      memory: join(mainDir, ".opencode", "memory.md"),
    });
    expect(callback.requests).toHaveLength(2);
    expect(callback.requests[1].body).toMatchObject({
      run_id: "run-layout",
      card_id: "card-1",
      project_id: "proj-1",
      operation: "landing_layout",
      exit_code: 0,
      result: {
        ok: true,
        landing_dir: join(dir, ".board-landings", "repo-abcd1234"),
      },
    });
    expect(callback.requests[1].auth).toBe(`Bearer ${RUN_TOKEN}`);
  });

  test("board_run_host_operation executes git_ensure_branch", async () => {
    callback = startCallbackServer();
    const dir = mkdtempSync(join(tmpdir(), "board-host-op-ensure-branch-"));
    const git = (args: string[]): string =>
      String(
        execFileSync("git", ["-C", dir, ...args], {
          encoding: "utf8",
          env: {
            ...process.env,
            GIT_AUTHOR_NAME: "Test User",
            GIT_AUTHOR_EMAIL: "test@example.com",
            GIT_COMMITTER_NAME: "Test User",
            GIT_COMMITTER_EMAIL: "test@example.com",
          },
        }),
      ).trim();
    execFileSync("git", ["init", "-b", "master", dir], { encoding: "utf8" });
    git(["config", "user.email", "test@example.com"]);
    git(["config", "user.name", "Test User"]);
    writeFileSync(join(dir, "base.txt"), "base\n");
    git(["add", "base.txt"]);
    git(["commit", "-m", "base"]);

    const workflowCache = new SessionWorkflowContextCache();
    const hook = createPromptHook(new SessionCredentialCache(), undefined, workflowCache);
    hook({
      sessionID: "ses-host-ensure-branch",
      prompt: {
        text: hostOperationPrompt(callback.url, "run-ensure-branch", "git_ensure_branch", {
          dir,
          branch: "feature/x",
        }),
      },
    });
    const tool = hostOperationTool(workflowCache);
    const result = await tool.execute(
      { run_id: "run-ensure-branch" },
      { sessionID: "ses-host-ensure-branch" },
    );
    const parsed = JSON.parse(result.content);
    expect(parsed.ok).toBe(true);
    expect(parsed.branch).toBe("feature/x");

    expect(callback.requests).toHaveLength(1);
    const call = callback.requests[0];
    expect(call.path).toBe("/api/workflow-commands/run-ensure-branch/complete");
    expect(call.auth).toBe(`Bearer ${RUN_TOKEN}`);
    expect(call.body).toMatchObject({
      run_id: "run-ensure-branch",
      card_id: "card-1",
      project_id: "proj-1",
      operation: "git_ensure_branch",
      args: { dir, branch: "feature/x" },
      exit_code: 0,
      result: { ok: true, branch: "feature/x" },
    });
    expect(git(["rev-parse", "--abbrev-ref", "HEAD"])).toBe("feature/x");
  });

  test("board_run_host_operation rejects mismatched run_id, shell contexts and missing context without leaking tokens", async () => {
    callback = startCallbackServer();
    const credentialCache = new SessionCredentialCache();
    const workflowCache = new SessionWorkflowContextCache();
    const hook = createPromptHook(credentialCache, undefined, workflowCache);
    hook({
      sessionID: "ses-host-reject",
      prompt: { text: hostOperationPrompt(callback.url, "run-host", "fs_stat", { path: "/tmp/x" }) },
    });
    hook({
      sessionID: "ses-shell-reject",
      prompt: { text: workflowPrompt(callback.url, "run-shell", "true", "/tmp", {}) },
    });
    const tool = hostOperationTool(workflowCache);

    const captureError = async (
      promise: Promise<unknown>,
      pattern: RegExp,
    ): Promise<Error> => {
      const err = (await promise.then(
        () => undefined,
        (e: unknown) => e,
      )) as Error | undefined;
      expect(err).toBeInstanceOf(Error);
      expect(err!.message).toMatch(pattern);
      expect(err!.message).not.toContain(RUN_TOKEN);
      return err!;
    };

    await captureError(
      tool.execute({ run_id: "wrong-run" }, { sessionID: "ses-host-reject" }),
      /run_id/,
    );
    await captureError(
      tool.execute({ run_id: "run-shell" }, { sessionID: "ses-shell-reject" }),
      /host[- ]operation|workflow-command|shell/i,
    );
    await captureError(
      tool.execute({ run_id: "run-none" }, { sessionID: "ses-host-missing" }),
      /no host (operation|workflow command) context/i,
    );
    expect(callback.requests).toHaveLength(0);
  });
});

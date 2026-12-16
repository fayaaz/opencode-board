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

// The board_* tool definitions registered via `ctx.tool.transform`.
//
// Thin client only: every tool resolves the session's cached per-card
// credentials, calls the same REST routes as the `board` CLI, and returns
// the JSON response as tool content. There is deliberately no card delete
// tool; `board_delete_link` only unlinks a card relation the token's
// allowlist permits.
import { spawn } from "node:child_process";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { basename, dirname, isAbsolute, resolve } from "node:path";
import {
  BoardError,
  imageContentTypeForPath,
  redactToken,
  type BoardClient,
  type BoardClientResolver,
} from "./board-client.ts";
import type { HostOperationContext, WorkflowContext } from "./prompt.ts";
import {
  executeHostOperation,
  runHostOperation,
  type HostOperationOutcome,
} from "./host-operations.ts";

/** The slice of the V2 tool-execution context the tools read. */
export interface ToolContextLike {
  sessionID: string;
  signal?: AbortSignal;
}

/**
 * Host-side hooks the plugin entrypoint supplies. Relative attachment
 * paths resolve against the *session's* working directory (the card
 * worktree for dispatched sessions), never the OpenCode server's process
 * cwd. Absolute paths bypass this lookup.
 */
export interface BoardToolRuntime {
  resolveSessionDirectory?: (sessionID: string) => Promise<string | undefined>;
  /** Resolve the latest per-run workflow command context for a session. */
  resolveWorkflowContext?: (sessionID: string) => Promise<WorkflowContext | undefined>;
  /** Resolve the latest per-run host operation context for a session. */
  resolveHostOperationContext?: (sessionID: string) => Promise<HostOperationContext | undefined>;
}

export interface BoardToolDefinition {
  name: string;
  description: string;
  input: Record<string, unknown>;
  execute: (input: Record<string, any>, context: ToolContextLike) => Promise<{ content: string }>;
}

const LIST_KINDS = "backlog|ready|in_progress|review|done|blocked (in-progress also accepted)";

function objectSchema(properties: Record<string, unknown>, required: string[]): Record<string, unknown> {
  return { type: "object", properties, required, additionalProperties: false };
}

function jsonResult(value: unknown): { content: string } {
  return { content: JSON.stringify(value, null, 2) };
}

function requireString(input: Record<string, any>, field: string): string {
  const value = input?.[field];
  if (typeof value !== "string" || !value.trim()) throw new BoardError(`${field} is required`);
  return value;
}

function optionalString(input: Record<string, any>, field: string): string | undefined {
  const value = input?.[field];
  return typeof value === "string" && value.trim() ? value : undefined;
}

function optionalNumber(input: Record<string, any>, field: string): number | undefined {
  const value = input?.[field];
  if (value === undefined || value === null || value === "") return undefined;
  const parsed = typeof value === "number" ? value : Number(value);
  if (!Number.isFinite(parsed)) throw new BoardError(`${field} must be a number`);
  return parsed;
}

/**
 * Resolve a tool's local path. Absolute paths are used verbatim; relative
 * paths are joined to the session's working directory. There is no silent
 * fallback to `process.cwd()` — that would point at the OpenCode server's
 * launch directory, not the agent's worktree.
 */
async function resolveLocalPath(
  rawPath: string,
  runtime: BoardToolRuntime,
  context: ToolContextLike,
): Promise<string> {
  if (isAbsolute(rawPath)) return rawPath;
  let directory: string | undefined;
  try {
    directory = await runtime.resolveSessionDirectory?.(String(context.sessionID));
  } catch {
    // Treat a failed session lookup like a missing directory, surfacing the
    // same actionable error without leaking the resolver's raw message.
    directory = undefined;
  }
  if (!directory?.trim()) {
    throw new BoardError(
      "cannot resolve the session working directory for a relative path; pass an absolute path",
    );
  }
  return resolve(directory, rawPath);
}

type ToolBody = (client: BoardClient, input: Record<string, any>, context: ToolContextLike) => Promise<unknown>;

export function createBoardTools(
  resolveClient: BoardClientResolver,
  runtime: BoardToolRuntime = {},
): BoardToolDefinition[] {
  const run =
    (body: ToolBody) =>
    async (input: Record<string, any>, context: ToolContextLike): Promise<{ content: string }> => {
      try {
        const client = await resolveClient(String(context.sessionID), context.signal);
        return jsonResult(await body(client, input ?? {}, context));
      } catch (err) {
        // BoardError messages are already token-redacted; redact again
        // defensively so no tool output can ever carry the credential.
        if (err instanceof Error) throw new Error(redactToken(err.message));
        throw err;
      }
    };

  return [
    {
      name: "board_list_cards",
      description: `List cards in the session's board project as JSON. Optional list_kind filter: ${LIST_KINDS}.`,
      input: objectSchema({ list_kind: { type: "string" } }, []),
      execute: run((client, input) => client.listCards({ listKind: optionalString(input, "list_kind") })),
    },
    {
      name: "board_get_card",
      description: "Get one board card by id as JSON.",
      input: objectSchema({ card_id: { type: "string" } }, ["card_id"]),
      execute: run((client, input) => client.getCard(requireString(input, "card_id"))),
    },
    {
      name: "board_create_card",
      description: `Create a card in the session's board project. list_kind: ${LIST_KINDS}. labels is a list of strings.`,
      input: objectSchema(
        {
          title: { type: "string" },
          list_kind: { type: "string" },
          priority: { type: "string" },
          description: { type: "string" },
          labels: { type: "array", items: { type: "string" } },
        },
        ["title"],
      ),
      execute: run((client, input) =>
        client.createCard({
          title: requireString(input, "title"),
          listKind: optionalString(input, "list_kind"),
          priority: optionalString(input, "priority"),
          description: optionalString(input, "description"),
          labels: Array.isArray(input.labels) ? input.labels.map(String) : input.labels,
        }),
      ),
    },
    {
      name: "board_update_card",
      description: "Update a card's title/description/priority/labels/list_kind. At least one field besides card_id is required.",
      input: objectSchema(
        {
          card_id: { type: "string" },
          title: { type: "string" },
          description: { type: "string" },
          priority: { type: "string" },
          labels: { type: "array", items: { type: "string" } },
          list_kind: { type: "string" },
        },
        ["card_id"],
      ),
      execute: run((client, input) =>
        client.updateCard(requireString(input, "card_id"), {
          title: optionalString(input, "title"),
          description: optionalString(input, "description"),
          priority: optionalString(input, "priority"),
          labels: Array.isArray(input.labels) ? input.labels.map(String) : input.labels,
          listKind: optionalString(input, "list_kind"),
        }),
      ),
    },
    {
      name: "board_move_card",
      description: `Move a card to a list kind: ${LIST_KINDS}. Comment the outcome on the card before moving it to done or blocked — the session token is revoked there.`,
      input: objectSchema({ card_id: { type: "string" }, list_kind: { type: "string" } }, ["card_id", "list_kind"]),
      execute: run((client, input) => client.moveCard(requireString(input, "card_id"), requireString(input, "list_kind"))),
    },
    {
      name: "board_comment_card",
      description: "Post a comment on a board card.",
      input: objectSchema({ card_id: { type: "string" }, body: { type: "string" } }, ["card_id", "body"]),
      execute: run((client, input) => client.commentCard(requireString(input, "card_id"), requireString(input, "body"))),
    },
    {
      name: "board_assign_card",
      description: "Pin an agent (by slug) on a board card.",
      input: objectSchema({ card_id: { type: "string" }, agent_slug: { type: "string" } }, ["card_id", "agent_slug"]),
      execute: run((client, input) =>
        client.assignCard(requireString(input, "card_id"), requireString(input, "agent_slug")),
      ),
    },
    {
      name: "board_list_links",
      description:
        "List every relation link involving a card (outgoing and incoming) as JSON, including each link's direction and the other card's ticket key and list.",
      input: objectSchema({ card_id: { type: "string" } }, ["card_id"]),
      execute: run((client, input) => client.listLinks(requireString(input, "card_id"))),
    },
    {
      name: "board_create_link",
      description:
        "Create a relation link from a card to another card (target is a card id or case-insensitive ticket key) and return the created link plus the card's links as JSON.",
      input: objectSchema(
        { card_id: { type: "string" }, target: { type: "string" }, relation: { type: "string" } },
        ["card_id", "target", "relation"],
      ),
      execute: run((client, input) =>
        client.createLink(requireString(input, "card_id"), {
          target: requireString(input, "target"),
          relation: requireString(input, "relation"),
        }),
      ),
    },
    {
      name: "board_delete_link",
      description:
        "Unlink a relation involving a card (either direction) by link id and return {deleted, links} as JSON. This removes only the link, never a card.",
      input: objectSchema({ card_id: { type: "string" }, link_id: { type: "string" } }, ["card_id", "link_id"]),
      execute: run((client, input) =>
        client.deleteLink(requireString(input, "card_id"), requireString(input, "link_id")),
      ),
    },
    {
      name: "board_list_attachments",
      description: "List a card's image attachment metadata as JSON (no bytes).",
      input: objectSchema({ card_id: { type: "string" } }, ["card_id"]),
      execute: run((client, input) => client.listAttachments(requireString(input, "card_id"))),
    },
    {
      name: "board_upload_attachment",
      description:
        "Upload a local PNG/JPEG/GIF/WebP image to a card (up to 10 MiB). Relative paths resolve against this session's working directory (the card worktree); absolute paths are used as-is.",
      input: objectSchema(
        {
          card_id: { type: "string" },
          path: { type: "string" },
          filename: { type: "string" },
          content_type: { type: "string" },
        },
        ["card_id", "path"],
      ),
      execute: run(async (client, input, context) => {
        const localPath = await resolveLocalPath(requireString(input, "path"), runtime, context);
        let data: Uint8Array;
        try {
          data = new Uint8Array(await readFile(localPath));
        } catch (err) {
          const reason = err instanceof Error ? err.message : String(err);
          throw new BoardError(`could not read ${localPath}: ${reason}`);
        }
        const filename = optionalString(input, "filename") ?? basename(localPath);
        const contentType =
          (optionalString(input, "content_type") ?? imageContentTypeForPath(localPath) ?? "")
            .split(";")[0]
            .trim()
            .toLowerCase();
        return client.uploadAttachment(requireString(input, "card_id"), { filename, contentType, data });
      }),
    },
    {
      name: "board_download_attachment",
      description:
        "Download one card image attachment to a local file. Relative paths resolve against this session's working directory (the card worktree); absolute paths are used as-is. Parent directories are created as needed.",
      input: objectSchema(
        { card_id: { type: "string" }, attachment_id: { type: "string" }, path: { type: "string" } },
        ["card_id", "attachment_id", "path"],
      ),
      execute: run(async (client, input, context) => {
        const cardId = requireString(input, "card_id");
        const attachmentId = requireString(input, "attachment_id");
        const localPath = await resolveLocalPath(requireString(input, "path"), runtime, context);
        const downloaded = await client.downloadAttachment(cardId, attachmentId, context.signal);
        try {
          await mkdir(dirname(localPath), { recursive: true });
          await writeFile(localPath, downloaded.data);
        } catch (err) {
          const reason = err instanceof Error ? err.message : String(err);
          throw new BoardError(`could not write ${localPath}: ${reason}`);
        }
        return {
          card_id: cardId,
          attachment_id: attachmentId,
          path: localPath,
          size_bytes: downloaded.data.byteLength,
          content_type: downloaded.contentType,
          filename: downloaded.filename,
        };
      }),
    },
    {
      name: "board_wait",
      description:
        "Wait for a card to reach review, done or blocked (the native equivalent of `board wait`). Returns outcome + CLI exit code: review=0, done=2, blocked=3, timeout=124. Bounded: default 600 s, max 3600 s; respects cancellation.",
      input: objectSchema(
        {
          card_id: { type: "string" },
          timeout_seconds: { type: "number" },
          interval_seconds: { type: "number" },
        },
        ["card_id"],
      ),
      execute: run(async (client, input, context) => {
        const cardId = requireString(input, "card_id");
        const result = await client.waitForCard(cardId, {
          timeoutSeconds: optionalNumber(input, "timeout_seconds"),
          intervalSeconds: optionalNumber(input, "interval_seconds"),
          signal: context.signal,
        });
        return {
          card_id: cardId,
          outcome: result.outcome,
          exit_code: result.exitCode,
          timed_out: result.outcome === "timeout",
          last_list_kind: result.lastListKind,
          card: result.card,
        };
      }),
    },
    {
      name: "board_review_verdict",
      description:
        "Submit the reviewer session's structured verdict for a card using the short-lived review-scoped board token (POST /api/cards/{id}/review-verdict). verdict: approve|request_changes|needs_human; feedback is the concise reviewer reasoning. The review token only authorizes this card's verdict endpoint.",
      input: objectSchema(
        {
          card_id: { type: "string" },
          verdict: { type: "string" },
          feedback: { type: "string" },
        },
        ["card_id", "verdict"],
      ),
      execute: run((client, input) =>
        client.submitReviewVerdict(requireString(input, "card_id"), {
          verdict: requireString(input, "verdict"),
          feedback: optionalString(input, "feedback") ?? "",
        }),
      ),
    },
    {
      name: "board_status",
      description:
        "Check board reachability (GET /healthz) and whether this session's cached token is still valid (GET /api/projects).",
      input: objectSchema({}, []),
      execute: run((client) => client.status()),
    },
    {
      name: "board_run_workflow_command",
      description:
        "Execute the pending OpenCode Board host workflow command for this session (exact command, cwd and env from the prompt's board-workflow context) in the host shell and report the structured exit code/output to the board callback.",
      input: objectSchema({ run_id: { type: "string" } }, ["run_id"]),
      execute: async (input, context) => {
        try {
          const runId = requireString(input ?? {}, "run_id");
          const workflow = await resolveWorkflow(runtime, context);
          if (workflow.run_id !== runId) {
            throw new BoardError("run_id does not match this session's workflow command");
          }
          if (workflow.kind === "host-operation") {
            throw new BoardError(
              "this session's board-workflow context is a host-operation, not a shell workflow-command; call board_run_host_operation instead",
            );
          }
          const result = await runHostShell(workflow);
          await postWorkflowResult(workflow, result);
          return jsonResult(result.public_result);
        } catch (err) {
          if (err instanceof Error) throw new Error(redactToken(err.message));
          throw err;
        }
      },
    },
    {
      name: "board_run_host_operation",
      description:
        "Execute the pending fixed deterministic OpenCode Board host operation for this session (operation name and fixed args from the prompt's board-workflow or board-host-operation context) on the host and report the structured JSON result to the board callback. It never runs an arbitrary shell command.",
      input: objectSchema({ run_id: { type: "string" } }, ["run_id"]),
      execute: async (input, context) => {
        let token: string | undefined;
        try {
          const runId = requireString(input ?? {}, "run_id");
          // Two host-operation protocols share this tool: the landing
          // workflow's `board-workflow` host-operation block (main) and the
          // host bridge's `board-host-operation` block. Prefer whichever
          // context the session actually carries.
          const workflow = await runtime.resolveWorkflowContext?.(String(context.sessionID));
          if (workflow) {
            token = workflow.token;
            if (workflow.run_id !== runId) {
              throw new BoardError("run_id does not match this session's host operation");
            }
            if (workflow.kind !== "host-operation") {
              throw new BoardError(
                "this session's board-workflow context is a shell workflow-command, not a host-operation; call board_run_workflow_command for shell commands",
              );
            }
            const operation = workflow.operation ?? "";
            const args = workflow.args ?? {};
            const started = Date.now();
            const result = await runHostOperation(operation, args, {
              timeoutMs: Math.max(1, workflow.timeout_seconds) * 1000,
            });
            const durationMs = Date.now() - started;
            const exitCode =
              typeof result === "object" &&
              result !== null &&
              (result as Record<string, unknown>).ok === false
                ? 1
                : 0;
            await postHostOperationResult(workflow, {
              run_id: workflow.run_id,
              card_id: workflow.card_id,
              project_id: workflow.project_id,
              operation,
              args,
              exit_code: exitCode,
              stdout: "",
              stderr: "",
              duration_ms: durationMs,
              timed_out: false,
              result,
            });
            return jsonResult(result);
          }
          const hostOperation = await resolveHostOperation(runtime, context);
          token = hostOperation.token;
          if (hostOperation.run_id !== runId) {
            throw new BoardError("run_id does not match this session's host operation");
          }
          const outcome = await executeHostOperation(hostOperation);
          await postBoardHostOperationResult(hostOperation, outcome);
          return jsonResult(outcome.public_result);
        } catch (err) {
          if (err instanceof Error) throw new Error(redactToken(err.message, token));
          throw err;
        }
      },
    },
    {
      name: "board_report_workflow_command",
      description:
        "Report the structured result of a pending OpenCode Board host workflow command (after running it with the host shell tool) to the authenticated per-run callback.",
      input: objectSchema(
        {
          run_id: { type: "string" },
          exit_code: { type: "number" },
          stdout: { type: "string" },
          stderr: { type: "string" },
          duration_ms: { type: "number" },
          timed_out: { type: "boolean" },
        },
        ["run_id"],
      ),
      execute: async (input, context) => {
        try {
          const runId = requireString(input ?? {}, "run_id");
          const workflow = await resolveWorkflow(runtime, context);
          if (workflow.run_id !== runId) {
            throw new BoardError("run_id does not match this session's workflow command");
          }
          const timedOut = input?.timed_out === true;
          const exitCode =
            typeof input?.exit_code === "number" && Number.isFinite(input.exit_code)
              ? Math.trunc(input.exit_code)
              : undefined;
          if (exitCode === undefined && !timedOut) {
            throw new BoardError("exit_code is required unless timed_out is true");
          }
          const durationMs =
            typeof input?.duration_ms === "number" && Number.isFinite(input.duration_ms) && input.duration_ms >= 0
              ? Math.trunc(input.duration_ms)
              : undefined;
          const result = {
            exit_code: exitCode ?? null,
            stdout: typeof input?.stdout === "string" ? input.stdout : "",
            stderr: typeof input?.stderr === "string" ? input.stderr : "",
            duration_ms: durationMs ?? null,
            timed_out: timedOut,
          };
          await postWorkflowResult(workflow, result);
          return jsonResult({ run_id: runId, reported: true, ...result });
        } catch (err) {
          if (err instanceof Error) throw new Error(redactToken(err.message));
          throw err;
        }
      },
    },
  ];
}

async function resolveWorkflow(runtime: BoardToolRuntime, context: ToolContextLike): Promise<WorkflowContext> {
  const workflow = await runtime.resolveWorkflowContext?.(String(context.sessionID));
  if (!workflow) {
    throw new BoardError(
      "no host workflow command context for this session (no board-workflow prompt block seen)",
    );
  }
  return workflow;
}

interface WorkflowExecResult {
  exit_code: number | null;
  stdout: string;
  stderr: string;
  duration_ms: number;
  timed_out: boolean;
  public_result: Record<string, unknown>;
}

const MAX_WORKFLOW_CAPTURE_CHARS = 200_000;

function appendBounded(current: string, chunk: Buffer): string {
  const next = current + chunk.toString("utf8");
  if (next.length <= MAX_WORKFLOW_CAPTURE_CHARS) return next;
  return next.slice(next.length - MAX_WORKFLOW_CAPTURE_CHARS);
}

function runHostShell(workflow: WorkflowContext): Promise<WorkflowExecResult> {
  return new Promise((resolvePromise) => {
    const started = Date.now();
    const env: Record<string, string | undefined> = { ...process.env, ...workflow.env };
    let stdout = "";
    let stderr = "";
    let timedOut = false;
    let settled = false;
    let child: ReturnType<typeof spawn>;
    try {
      child = spawn("sh", ["-c", workflow.command], {
        cwd: workflow.cwd,
        env,
        stdio: ["ignore", "pipe", "pipe"],
        detached: process.platform !== "win32",
      });
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      resolvePromise({
        exit_code: 1,
        stdout: "",
        stderr: message,
        duration_ms: Date.now() - started,
        timed_out: false,
        public_result: {
          run_id: workflow.run_id,
          exit_code: 1,
          stdout: "",
          stderr: message,
          duration_ms: Date.now() - started,
          timed_out: false,
        },
      });
      return;
    }
    const killTree = () => {
      try {
        if (child.pid && process.platform !== "win32") process.kill(-child.pid, "SIGKILL");
        else child.kill("SIGKILL");
      } catch {
        try {
          child.kill("SIGKILL");
        } catch {
          // best effort
        }
      }
    };
    const timer = setTimeout(() => {
      timedOut = true;
      killTree();
    }, Math.max(1, workflow.timeout_seconds) * 1000);
    child.stdout?.on("data", (chunk: Buffer) => {
      stdout = appendBounded(stdout, chunk);
    });
    child.stderr?.on("data", (chunk: Buffer) => {
      stderr = appendBounded(stderr, chunk);
    });
    child.on("error", (err) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      const message = err instanceof Error ? err.message : String(err);
      const duration = Date.now() - started;
      resolvePromise({
        exit_code: 1,
        stdout,
        stderr: stderr ? `${stderr}
${message}` : message,
        duration_ms: duration,
        timed_out: timedOut,
        public_result: {
          run_id: workflow.run_id,
          exit_code: 1,
          stdout,
          stderr: stderr ? `${stderr}
${message}` : message,
          duration_ms: duration,
          timed_out: timedOut,
        },
      });
    });
    child.on("close", (code) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      const duration = Date.now() - started;
      const exitCode = timedOut ? null : code ?? 1;
      resolvePromise({
        exit_code: exitCode,
        stdout,
        stderr,
        duration_ms: duration,
        timed_out: timedOut,
        public_result: {
          run_id: workflow.run_id,
          exit_code: exitCode,
          stdout,
          stderr,
          duration_ms: duration,
          timed_out: timedOut,
        },
      });
    });
  });
}

async function postWorkflowCallback(
  workflow: WorkflowContext,
  payload: Record<string, unknown>,
  label: string,
): Promise<void> {
  let response: Response;
  try {
    response = await fetch(workflow.callback_url, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${workflow.token}`,
      },
      body: JSON.stringify(payload),
    });
  } catch (err) {
    const reason = err instanceof Error ? err.message : String(err);
    throw new BoardError(
      redactToken(`could not reach board ${label} callback: ${reason}`, workflow.token),
    );
  }
  if (!response.ok) {
    const raw = await response.text().catch(() => "");
    throw new BoardError(
      redactToken(
        `${label} callback failed (HTTP ${response.status}): ${raw || "request failed"}`,
        workflow.token,
      ),
      response.status,
    );
  }
}

async function postHostOperationResult(
  workflow: WorkflowContext,
  payload: Record<string, unknown>,
): Promise<void> {
  await postWorkflowCallback(workflow, payload, "host-operation");
}

async function resolveHostOperation(
  runtime: BoardToolRuntime,
  context: ToolContextLike,
): Promise<HostOperationContext> {
  const hostOperation = await runtime.resolveHostOperationContext?.(String(context.sessionID));
  if (!hostOperation) {
    throw new BoardError(
      "no host operation context for this session (no board-host-operation prompt block seen)",
    );
  }
  return hostOperation;
}

async function postBoardHostOperationResult(
  hostOperation: HostOperationContext,
  outcome: HostOperationOutcome,
): Promise<void> {
  const payload: Record<string, unknown> = {
    run_id: hostOperation.run_id,
    card_id: hostOperation.card_id,
    project_id: hostOperation.project_id,
    operation: hostOperation.operation,
    ok: outcome.ok,
    result: outcome.result,
    error: outcome.error,
    duration_ms: outcome.duration_ms,
    timed_out: outcome.timed_out,
  };
  let response: Response;
  try {
    response = await fetch(hostOperation.callback_url, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${hostOperation.token}`,
      },
      body: JSON.stringify(payload),
    });
  } catch (err) {
    const reason = err instanceof Error ? err.message : String(err);
    throw new BoardError(
      redactToken(`could not reach board host operation callback: ${reason}`, hostOperation.token),
    );
  }
  if (!response.ok) {
    const raw = await response.text().catch(() => "");
    throw new BoardError(
      redactToken(
        `host operation callback failed (HTTP ${response.status}): ${raw || "request failed"}`,
        hostOperation.token,
      ),
      response.status,
    );
  }
}

async function postWorkflowResult(
  workflow: WorkflowContext,
  result: {
    exit_code: number | null;
    stdout: string;
    stderr: string;
    duration_ms: number | null;
    timed_out: boolean;
  },
): Promise<void> {
  const payload: Record<string, unknown> = {
    run_id: workflow.run_id,
    card_id: workflow.card_id,
    project_id: workflow.project_id,
    command: workflow.command,
    cwd: workflow.cwd,
    exit_code: result.exit_code,
    stdout: result.stdout,
    stderr: result.stderr,
    duration_ms: result.duration_ms,
    timed_out: result.timed_out,
  };
  await postWorkflowCallback(workflow, payload, "workflow");
}

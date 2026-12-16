// The board_* tool definitions registered via `ctx.tool.transform`.
//
// Thin client only: every tool resolves the session's cached per-card
// credentials, calls the same REST routes as the `board` CLI, and returns
// the JSON response as tool content. There is deliberately no delete
// tool.
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { basename, dirname, isAbsolute, resolve } from "node:path";
import {
  BoardError,
  imageContentTypeForPath,
  redactToken,
  type BoardClient,
  type BoardClientResolver,
} from "./board-client.ts";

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
  ];
}

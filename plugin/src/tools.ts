// The board_* tool definitions registered via `ctx.tool.transform`.
//
// Thin client only: every tool resolves the session's cached per-card
// credentials, calls the same REST routes as the `board` CLI, and returns
// the JSON response as tool content. There is deliberately no delete
// tool, and attachments / `board wait` stay CLI-only in v1.
import { BoardError, redactToken, type BoardClient, type BoardClientResolver } from "./board-client.ts";

/** The slice of the V2 tool-execution context the tools read. */
export interface ToolContextLike {
  sessionID: string;
  signal?: AbortSignal;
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

type ToolBody = (client: BoardClient, input: Record<string, any>) => Promise<unknown>;

export function createBoardTools(resolveClient: BoardClientResolver): BoardToolDefinition[] {
  const run =
    (body: ToolBody) =>
    async (input: Record<string, any>, context: ToolContextLike): Promise<{ content: string }> => {
      const client = await resolveClient(String(context.sessionID), context.signal);
      try {
        return jsonResult(await body(client, input ?? {}));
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
      name: "board_status",
      description:
        "Check board reachability (GET /healthz) and whether this session's cached token is still valid (GET /api/projects).",
      input: objectSchema({}, []),
      execute: run((client) => client.status()),
    },
  ];
}

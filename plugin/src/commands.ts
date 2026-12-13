// The read-only `/board` command, registered via `ctx.command.transform`.
//
// Executing `/board [list-kind]` fetches the board (GETs only) and sends
// a follow-up prompt carrying the snapshot, so the model can present it.
// It never mutates the board; writes belong to the board_* tools.
import { normalizeListKind, redactToken, type BoardClientResolver } from "./board-client.ts";

const KNOWN_KINDS = new Set(["backlog", "ready", "in_progress", "review", "done", "blocked"]);

export interface BoardCommandDefinition {
  name: string;
  description: string;
  execute: (input: {
    sessionID: string;
    prompt: { text: string; [key: string]: unknown };
    delivery: string;
  }) => Promise<void>;
}

export type PromptSessionFn = (input: Record<string, unknown>) => Promise<unknown>;

/** Treat the command argument as a list-kind filter when it names one. */
export function boardCommandFilter(text: string): string | undefined {
  const trimmed = (text ?? "").trim();
  if (!trimmed) return undefined;
  const normalized = normalizeListKind(trimmed.split(/\s+/)[0] ?? "");
  return KNOWN_KINDS.has(normalized) ? normalized : undefined;
}

export function createBoardCommand(
  resolveClient: BoardClientResolver,
  promptSession: PromptSessionFn,
): BoardCommandDefinition {
  return {
    name: "board",
    description: "Show a read-only snapshot of the OpenCode Board (optional list-kind filter, e.g. /board in-progress).",
    execute: async ({ sessionID, prompt, delivery }) => {
      const argument = prompt?.text?.trim() ?? "";
      const filter = boardCommandFilter(argument);
      let text: string;
      try {
        const client = await resolveClient(String(sessionID));
        const cards = await client.listCards({ listKind: filter });
        text =
          `Board snapshot (read-only; fetched via the opencode-board plugin):\n\n` +
          JSON.stringify(cards, null, 2) +
          `\n\nPresent this board snapshot to the user concisely. Do not modify any card${filter ? `; filter applied: ${filter}` : ""}.`;
      } catch (err) {
        const message = err instanceof Error ? redactToken(err.message) : "board lookup failed";
        const expired = /401|expired or revoked/.test(message);
        text =
          `Board lookup failed: ${message}\n\n` +
          (expired
            ? "The cached board token was rejected (expired or revoked); it has been cleared. " +
              "Tell the user, and suggest the board CLI fallback if a fresh BOARD_TOKEN is available."
            : "Tell the user the board could not be read, and suggest the board CLI fallback. Do not retry with mutations.");
      }
      await promptSession({ ...(prompt ?? {}), sessionID, text, delivery });
    },
  };
}

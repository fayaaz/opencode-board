// @fayaaz/opencode-board — optional V2 server plugin for OpenCode Board.
//
// Thin client only: board_* tools, a read-only /board command, and the
// embedded opencode-board skill. Authentication reuses the per-card
// dispatch token (parsed from the board's prompt, never configured):
// the only accepted plugin option is an optional fallback `url`. This
// plugin never launches, stops, or configures the board server.
import { Plugin, Skill } from "@opencode/plugin";
import { createBoardClientResolver } from "./board-client.ts";
import { createBoardCommand } from "./commands.ts";
import {
  SessionContextCache,
  SessionCredentialCache,
  SessionHostOperationContextCache,
  SessionWorkflowContextCache,
  createPromptHook,
  normalizeBoardUrl,
} from "./prompt.ts";
import { addBoardSkill, createBoardSkill, type BoardSkillFactories } from "./skill.ts";
import { createBoardTools } from "./tools.ts";

function skillFactories(): BoardSkillFactories {
  const skill = Skill as any;
  const factories: BoardSkillFactories = {};
  if (typeof skill?.ID?.make === "function") factories.id = skill.ID.make;
  if (typeof skill?.Name?.make === "function") factories.name = skill.Name.make;
  const pathMake = skill?.Info?.fields?.path?.make;
  if (typeof pathMake === "function") factories.path = pathMake;
  return factories;
}

export default Plugin.define({
  id: "opencode-board",
  async setup(ctx) {
    // Options are limited to { url? }: no token/password/cookie option and
    // no new minting path — credentials come only from dispatch prompts.
    const optionUrl = typeof ctx.options?.url === "string" ? normalizeBoardUrl(ctx.options.url) : undefined;

    const cache = new SessionCredentialCache();
    const workflowCache = new SessionWorkflowContextCache();
    const hostOperationCache = new SessionHostOperationContextCache();
    /**
     * Cached per-session context, falling back to one best-effort scan of the
     * session's recent messages.
     */
    const resolveCachedContext = async <T>(
      sessionCache: SessionContextCache<T>,
      sessionID: string,
    ): Promise<T | undefined> => {
      let found = sessionCache.get(sessionID);
      if (!found) {
        try {
          const messages = await ctx.session.context({ sessionID: sessionID as any });
          found = sessionCache.observeMessages(sessionID, messages, optionUrl);
        } catch {
          // best-effort cache-miss scan
        }
      }
      return found;
    };
    const resolveClient = createBoardClientResolver({
      cache,
      defaultUrl: optionUrl,
      loadMessages: async (sessionID) => ctx.session.context({ sessionID: sessionID as any }),
    });

    await ctx.session.hook(
      "prompt",
      createPromptHook(cache, optionUrl, workflowCache, hostOperationCache) as any,
    );

    const tools = createBoardTools(resolveClient, {
      // Relative attachment paths belong to the session's working
      // directory (the dispatched card's worktree), not the OpenCode
      // server process cwd.
      resolveSessionDirectory: async (sessionID) => {
        const info = (await ctx.session.get({ sessionID: sessionID as any })) as {
          location?: { directory?: string };
        };
        return info?.location?.directory;
      },
      resolveWorkflowContext: (sessionID) =>
        resolveCachedContext(workflowCache, sessionID),
      resolveHostOperationContext: (sessionID) =>
        resolveCachedContext(hostOperationCache, sessionID),
    });
    await ctx.tool.transform((editor) => {
      for (const tool of tools) (editor as any).add(tool);
    });

    const boardCommand = createBoardCommand(resolveClient, async (input) => ctx.session.prompt(input as any));
    await ctx.command.transform((editor) => {
      editor.add(boardCommand as any);
    });

    const skill = createBoardSkill(ctx.location?.directory, skillFactories());
    await ctx.skill.transform((editor) => {
      addBoardSkill(editor as any, skill);
    });
  },
});

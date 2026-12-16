import { describe, expect, mock, test } from "bun:test";

// The entrypoint imports @opencode/plugin; mock it so the wiring test runs
// without installing the package (real loading is verified manually with
// `opencode plugin add`).
mock.module("@opencode/plugin", () => ({
  Plugin: {
    define: (definition: unknown) => definition,
  },
  Skill: {
    ID: { make: (v: string) => v },
    Name: { make: (v: string) => v },
    Info: { fields: { path: { make: (v: string) => v } } },
  },
}));

const plugin = (await import("../src/index.ts")).default as {
  id: string;
  setup: (ctx: unknown) => Promise<void>;
};

describe("plugin entrypoint", () => {
  test("default-exports Plugin.define({ id: 'opencode-board', setup }) registering via ctx", async () => {
    expect(plugin.id).toBe("opencode-board");

    const hooks: { name: string; callback: unknown }[] = [];
    const tools: { name: string }[] = [];
    const commands: { name: string }[] = [];
    const skills: Record<string, unknown>[] = [];

    const ctx = {
      options: {},
      location: { directory: "/workspace/project" },
      session: {
        hook: async (name: string, callback: unknown) => {
          hooks.push({ name, callback });
          return { dispose: async () => {} };
        },
        context: async () => [],
      },
      tool: {
        transform: async (cb: (editor: unknown) => void) => {
          cb({
            add: (tool: { name: string }) => tools.push(tool),
            namespace: () => {},
          });
          return { dispose: async () => {} };
        },
      },
      command: {
        transform: async (cb: (editor: unknown) => void) => {
          cb({ add: (d: { name: string }) => commands.push(d) });
          return { dispose: async () => {} };
        },
      },
      skill: {
        transform: async (cb: (editor: unknown) => void) => {
          cb({ add: (s: Record<string, unknown>) => skills.push(s) });
          return { dispose: async () => {} };
        },
      },
    };

    await plugin.setup(ctx);

    expect(hooks.map((h) => h.name)).toEqual(["prompt"]);
    expect(tools.map((t) => t.name).sort()).toEqual(
      [
        "board_assign_card",
        "board_comment_card",
        "board_create_card",
        "board_create_link",
        "board_delete_link",
        "board_download_attachment",
        "board_get_card",
        "board_list_attachments",
        "board_list_cards",
        "board_list_links",
        "board_move_card",
        "board_report_workflow_command",
        "board_review_verdict",
        "board_run_host_operation",
        "board_run_workflow_command",
        "board_status",
        "board_update_card",
        "board_upload_attachment",
        "board_wait",
      ].sort(),
    );
    expect(commands.map((c) => c.name)).toEqual(["board"]);
    expect(skills).toHaveLength(1);
    expect(skills[0]).toMatchObject({ id: "opencode-board", autoinvoke: true });
  });
});

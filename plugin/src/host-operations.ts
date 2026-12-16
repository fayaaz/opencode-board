// Host-side execution of board host operations.
//
// The board container is a pure control plane and cannot read or write host
// project/worktree files. A `board-host-operation` prompt block names one
// operation (and its params) plus a one-time callback token; the native
// `board_run_host_operation` tool executes it here on the host and reports
// the structured result. Everything is deterministic and shell-free: git is
// spawned directly with a strict subcommand allowlist, and filesystem access
// only accepts absolute host paths.
import { spawn } from "node:child_process";
import {
  access,
  copyFile,
  mkdir,
  readFile,
  readdir,
  realpath,
  rm,
  stat,
  writeFile,
} from "node:fs/promises";
import { dirname, isAbsolute, join, relative, resolve } from "node:path";
import { redactToken } from "./board-client.ts";
import type { HostOperationContext } from "./prompt.ts";

/** Upper bound for captured process output or file content (chars). */
export const MAX_HOST_OUTPUT_CHARS = 1_000_000;

/** Git subcommands the host bridge may run (everything the board uses today). */
export const SAFE_GIT_SUBCOMMANDS: ReadonlySet<string> = new Set([
  "rev-parse",
  "status",
  "show-ref",
  "checkout",
  "merge-base",
  "rev-list",
  "add",
  "commit",
  "worktree",
  "merge",
  "rebase",
  "diff",
  "ls-files",
  "restore",
  "stash",
  "branch",
]);

export interface HostOperationOutcome {
  ok: boolean;
  result: unknown;
  error?: string;
  duration_ms: number;
  timed_out: boolean;
  /** Redacted payload safe to return as tool content. */
  public_result: Record<string, unknown>;
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/** Absolute host path only, no NUL bytes. */
function requireAbsolutePath(raw: unknown, field: string): string {
  if (typeof raw !== "string" || !raw.trim()) throw new Error(`${field} is required`);
  if (raw.includes("\u0000")) throw new Error(`${field} must not contain NUL bytes`);
  if (!isAbsolute(raw)) throw new Error(`${field} must be an absolute host path`);
  return raw;
}

function requireStringArray(raw: unknown, field: string): string[] {
  if (!Array.isArray(raw) || raw.length === 0) throw new Error(`${field} must be a non-empty array`);
  return raw.map((value, index) => {
    if (typeof value !== "string") throw new Error(`${field}[${index}] must be a string`);
    return value;
  });
}

/** Reject control characters (newline/tab stay allowed for commit messages). */
function hasForbiddenControlChars(value: string): boolean {
  return /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/.test(value);
}

function validateGitArgs(args: string[]): void {
  const subcommand = args[0];
  if (!SAFE_GIT_SUBCOMMANDS.has(subcommand)) {
    throw new Error(`git subcommand \`${subcommand}\` is not allowed by the host bridge`);
  }
  for (const arg of args) {
    if (hasForbiddenControlChars(arg)) {
      throw new Error("git arguments must not contain control characters");
    }
    if (arg === "-c" || arg === "--exec-path" || arg.startsWith("--exec-path=") || arg.startsWith("--config-env=")) {
      throw new Error(`git argument \`${arg}\` is not allowed by the host bridge`);
    }
  }
}

function defaultGitEnv(): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = { ...process.env };
  for (const [key, value] of [
    ["GIT_AUTHOR_NAME", "opencode-board"],
    ["GIT_COMMITTER_NAME", "opencode-board"],
    ["GIT_AUTHOR_EMAIL", "board@local"],
    ["GIT_COMMITTER_EMAIL", "board@local"],
  ] as const) {
    if (env[key] === undefined) env[key] = value;
  }
  return env;
}

function appendBounded(current: string, chunk: Buffer): string {
  const next = current + chunk.toString("utf8");
  if (next.length <= MAX_HOST_OUTPUT_CHARS) return next;
  return next.slice(next.length - MAX_HOST_OUTPUT_CHARS);
}

interface ProcessOutcome {
  success: boolean;
  output: string;
  timed_out: boolean;
}

function killTree(child: ReturnType<typeof spawn>): void {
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
}

/**
 * Run `git -C dir args` without a shell, combining stdout+stderr exactly like
 * the former Rust `run_git` (stdout first, stderr appended). Timeout-bounded
 * and cancellable-by-kill.
 */
export function runHostGit(dir: string, args: string[], timeoutSeconds: number): Promise<ProcessOutcome> {
  return new Promise((resolvePromise) => {
    let child: ReturnType<typeof spawn>;
    try {
      child = spawn("git", ["-C", dir, ...args], {
        env: defaultGitEnv(),
        stdio: ["ignore", "pipe", "pipe"],
        detached: process.platform !== "win32",
        shell: false,
      });
    } catch (err) {
      resolvePromise({ success: false, output: `failed to run git: ${errorMessage(err)}`, timed_out: false });
      return;
    }
    let stdout = "";
    let stderr = "";
    let settled = false;
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      killTree(child);
    }, Math.max(1, timeoutSeconds) * 1000);
    const finish = (code: number | null, spawnError?: string) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (spawnError) {
        stderr = stderr ? `${stderr}\n${spawnError}` : spawnError;
      }
      let combined = stdout;
      if (stderr) {
        if (combined && !combined.endsWith("\n")) combined += "\n";
        combined += stderr;
      }
      if (timedOut) {
        if (combined && !combined.endsWith("\n")) combined += "\n";
        combined += `host git operation timed out after ${Math.max(1, timeoutSeconds)} second(s)`;
      }
      resolvePromise({ success: !timedOut && code === 0, output: combined, timed_out: timedOut });
    };
    child.stdout?.on("data", (chunk: Buffer) => {
      stdout = appendBounded(stdout, chunk);
    });
    child.stderr?.on("data", (chunk: Buffer) => {
      stderr = appendBounded(stderr, chunk);
    });
    child.on("error", (err) => finish(1, errorMessage(err)));
    child.on("close", (code) => finish(code));
  });
}

async function runGitOperation(
  params: Record<string, unknown>,
  timeoutSeconds: number,
): Promise<Record<string, unknown>> {
  const dir = requireAbsolutePath(params.dir, "dir");
  const args = requireStringArray(params.args, "args");
  validateGitArgs(args);
  const outcome = await runHostGit(dir, args, timeoutSeconds);
  return { success: outcome.success, output: outcome.output, timed_out: outcome.timed_out };
}

/** Wrap a filesystem action so failures become structured `{ok:false,error}`. */
async function fsStructured(
  action: () => Promise<Record<string, unknown>>,
): Promise<Record<string, unknown>> {
  try {
    return { ok: true, ...(await action()) };
  } catch (err) {
    return { ok: false, error: errorMessage(err) };
  }
}

interface HostAgentFile {
  name: string;
  slug: string;
  file: string;
  size: number;
  content?: string;
}

/** `.md` agent files in `<project>/.opencode/agents` (empty when missing). */
async function listAgentFiles(
  projectDir: string,
  includeContent = false,
): Promise<HostAgentFile[]> {
  const agentsDir = join(projectDir, ".opencode", "agents");
  let entries;
  try {
    entries = await readdir(agentsDir, { withFileTypes: true });
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "ENOENT") return [];
    throw err;
  }
  const agents: HostAgentFile[] = [];
  for (const entry of entries) {
    if (!entry.isFile() || !entry.name.endsWith(".md")) continue;
    const file = join(agentsDir, entry.name);
    const info = await stat(file);
    const name = entry.name.slice(0, -".md".length);
    const agent: HostAgentFile = { name, slug: name, file, size: info.size };
    if (includeContent) agent.content = await readFile(file, "utf8");
    agents.push(agent);
  }
  agents.sort((a, b) => a.name.localeCompare(b.name));
  return agents;
}

/** Is `candidate` the same path as `root` or below it (component-wise)? */
function isUnderRoot(candidate: string, root: string): boolean {
  const rel = relative(root, candidate);
  return rel === "" || (!rel.startsWith("..") && !isAbsolute(rel));
}

async function dispatch(context: HostOperationContext): Promise<unknown> {
  const params = context.params ?? {};
  switch (context.operation) {
    case "git":
      return runGitOperation(params, context.timeout_seconds);
    case "fs.read_file": {
      const path = requireAbsolutePath(params.path, "path");
      return fsStructured(async () => {
        const data = await readFile(path);
        return { path, content: data.toString("utf8"), size_bytes: data.byteLength };
      });
    }
    case "fs.exists": {
      const path = requireAbsolutePath(params.path, "path");
      return fsStructured(async () => {
        try {
          await access(path);
          return { path, exists: true };
        } catch {
          return { path, exists: false };
        }
      });
    }
    case "fs.is_file": {
      const path = requireAbsolutePath(params.path, "path");
      return fsStructured(async () => {
        try {
          const info = await stat(path);
          return { path, is_file: info.isFile() };
        } catch {
          return { path, is_file: false };
        }
      });
    }
    case "fs.is_dir": {
      const path = requireAbsolutePath(params.path, "path");
      return fsStructured(async () => {
        try {
          const info = await stat(path);
          return { path, is_dir: info.isDirectory() };
        } catch {
          return { path, is_dir: false };
        }
      });
    }
    case "fs.canonicalize": {
      const path = requireAbsolutePath(params.path, "path");
      return fsStructured(async () => ({
        path,
        // Same fallback as the local helper: a missing path normalizes lexically.
        canonical: await realpath(path).catch(() => resolve(path)),
      }));
    }
    case "fs.list_dir": {
      const path = requireAbsolutePath(params.path, "path");
      return fsStructured(async () => {
        const entries = await readdir(path, { withFileTypes: true });
        return {
          path,
          entries: entries
            .map((entry) => ({
              name: entry.name,
              type: entry.isDirectory() ? "dir" : entry.isFile() ? "file" : entry.isSymbolicLink() ? "symlink" : "other",
            }))
            .sort((a, b) => a.name.localeCompare(b.name)),
        };
      });
    }
    case "fs.write_file": {
      const path = requireAbsolutePath(params.path, "path");
      if (typeof params.content !== "string") throw new Error("content is required");
      return fsStructured(async () => {
        await writeFile(path, params.content as string, "utf8");
        const info = await stat(path);
        return { path, size_bytes: info.size };
      });
    }
    case "fs.create_dir_all": {
      const path = requireAbsolutePath(params.path, "path");
      return fsStructured(async () => {
        await mkdir(path, { recursive: true });
        return { path, created: true };
      });
    }
    case "fs.remove_path": {
      const path = requireAbsolutePath(params.path, "path");
      if (resolve(path) === "/") throw new Error("refusing to remove the host filesystem root");
      const recursive = params.recursive === true;
      return fsStructured(async () => {
        try {
          await access(path);
        } catch {
          // Same as the local helper: removing a missing path is a no-op.
          return { path, removed: false, recursive };
        }
        await rm(path, { recursive, force: false });
        return { path, removed: true, recursive };
      });
    }
    case "agents.list": {
      const projectDir = requireAbsolutePath(params.project_dir ?? params.dir, "project_dir");
      return fsStructured(async () => ({
        project_dir: projectDir,
        agents: await listAgentFiles(projectDir, true),
      }));
    }
    case "agents.copy": {
      const fromDir = requireAbsolutePath(params.from_dir ?? params.project_dir, "project_dir");
      const toDir = requireAbsolutePath(params.to_dir ?? params.worktree_dir, "worktree_dir");
      const assignedSource =
        typeof params.assigned_source === "string" && params.assigned_source.trim()
          ? params.assigned_source.trim()
          : undefined;
      if (assignedSource) {
        try {
          await access(assignedSource);
        } catch {
          throw new Error(`agent file missing: ${assignedSource}`);
        }
      }
      return fsStructured(async () => {
        const agents = await listAgentFiles(fromDir);
        if (agents.length === 0) {
          return { from_dir: fromDir, to_dir: toDir, copied: [] };
        }
        const destination = join(toDir, ".opencode", "agents");
        await mkdir(destination, { recursive: true });
        const copied: string[] = [];
        for (const agent of agents) {
          const target = join(destination, `${agent.name}.md`);
          await copyFile(agent.file, target);
          copied.push(agent.name);
        }
        return { from_dir: fromDir, to_dir: toDir, destination, copied };
      });
    }
    case "project.probe": {
      const path = requireAbsolutePath(params.path, "path");
      const roots = Array.isArray(params.roots)
        ? params.roots.filter(
            (root): root is string => typeof root === "string" && root.trim() !== "",
          )
        : [];
      return fsStructured(async () => {
        let exists = true;
        let isDir = false;
        try {
          isDir = (await stat(path)).isDirectory();
        } catch {
          exists = false;
        }
        let isGit = false;
        if (exists && isDir) {
          try {
            await access(join(path, ".git"));
            isGit = true;
          } catch {
            isGit = false;
          }
        }
        // Match the local helper: realpath when possible, else lexical
        // normalization, so a missing/racing path still yields a canonical form.
        const canonical = await realpath(path).catch(() => resolve(path));
        let underRoot = false;
        for (const root of roots) {
          const canonicalRoot = await realpath(root).catch(() => resolve(root));
          if (isUnderRoot(canonical, canonicalRoot)) {
            underRoot = true;
            break;
          }
        }
        return {
          path,
          exists,
          is_dir: isDir,
          is_git: isGit,
          canonical,
          under_root: underRoot,
          parent: dirname(canonical),
        };
      });
    }
    default:
      throw new Error(`unknown host operation: ${context.operation}`);
  }
}

/** Execute one host operation and shape the callback/tool payload. */
export async function executeHostOperation(context: HostOperationContext): Promise<HostOperationOutcome> {
  const started = Date.now();
  try {
    const result = await dispatch(context);
    const duration = Date.now() - started;
    const timedOut =
      typeof result === "object" && result !== null && (result as Record<string, unknown>).timed_out === true;
    return {
      ok: true,
      result,
      duration_ms: duration,
      timed_out: timedOut,
      public_result: {
        run_id: context.run_id,
        operation: context.operation,
        ok: true,
        result,
        duration_ms: duration,
        timed_out: timedOut,
      },
    };
  } catch (err) {
    const duration = Date.now() - started;
    const message = redactToken(errorMessage(err), context.token);
    return {
      ok: false,
      result: { ok: false, error: message },
      error: message,
      duration_ms: duration,
      timed_out: false,
      public_result: {
        run_id: context.run_id,
        operation: context.operation,
        ok: false,
        error: message,
        duration_ms: duration,
        timed_out: false,
      },
    };
  }
}

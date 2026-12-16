// Deterministic host operations executed by the `board_run_host_operation`
// plugin tool. These are fixed filesystem and git plumbing operations with
// structured JSON results; git is always invoked with argument arrays (never
// via a shell string) and arbitrary commands are never accepted.
import { spawn } from "node:child_process";
import { mkdir, open, rm, stat, unlink, writeFile } from "node:fs/promises";
import { basename, dirname, isAbsolute, join } from "node:path";

const MAX_READ_BYTES = 1024 * 1024;
const MAX_CAPTURE_CHARS = 200_000;
const DEFAULT_GIT_TIMEOUT_MS = 120_000;

type Args = Record<string, unknown>;

export interface HostOperationOptions {
  timeoutMs?: number;
}

function argStr(args: Args, key: string): string | undefined {
  const value = args[key];
  return typeof value === "string" ? value : undefined;
}

function argStrings(args: Args, key: string): string[] {
  const value = args[key];
  if (!Array.isArray(value)) return [];
  return value.filter((item): item is string => typeof item === "string");
}

function argBool(args: Args, key: string): boolean {
  return args[key] === true;
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function isNotFound(err: unknown): boolean {
  return (err as NodeJS.ErrnoException | undefined)?.code === "ENOENT";
}

function combineOutputs(parts: string[]): string {
  return parts
    .map((part) => part.replace(/\s+$/, ""))
    .filter((part) => part.length > 0)
    .join("\n");
}

function appendBounded(current: string, chunk: Buffer): string {
  const next = current + chunk.toString("utf8");
  if (next.length <= MAX_CAPTURE_CHARS) return next;
  return next.slice(next.length - MAX_CAPTURE_CHARS);
}

interface GitResult {
  ok: boolean;
  stdout: string;
  stderr: string;
  output: string;
}

function defaultIdentityEnv(): Record<string, string> {
  const envs: Record<string, string> = {};
  if (process.env.GIT_AUTHOR_NAME === undefined) envs.GIT_AUTHOR_NAME = "opencode-board";
  if (process.env.GIT_COMMITTER_NAME === undefined) envs.GIT_COMMITTER_NAME = "opencode-board";
  if (process.env.GIT_AUTHOR_EMAIL === undefined) envs.GIT_AUTHOR_EMAIL = "board@local";
  if (process.env.GIT_COMMITTER_EMAIL === undefined) envs.GIT_COMMITTER_EMAIL = "board@local";
  return envs;
}

function gitWithEnv(
  dir: string,
  args: string[],
  envs: Record<string, string> = {},
  timeoutMs = DEFAULT_GIT_TIMEOUT_MS,
): Promise<GitResult> {
  return new Promise((resolvePromise) => {
    let stdout = "";
    let stderr = "";
    let settled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let child: ReturnType<typeof spawn>;
    try {
      child = spawn("git", ["-C", dir, ...args], {
        env: { ...process.env, ...defaultIdentityEnv(), ...envs },
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch (err) {
      const message = errorMessage(err);
      resolvePromise({ ok: false, stdout: "", stderr: message, output: message });
      return;
    }
    const finish = (ok: boolean, extraErr?: string) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      if (extraErr !== undefined) {
        if (stderr.trim()) {
          stderr = `${stderr.replace(/\s+$/, "")}\n${extraErr}`;
        } else {
          stderr = extraErr;
        }
      }
      resolvePromise({
        ok,
        stdout,
        stderr,
        output: combineOutputs([stdout, stderr]),
      });
    };
    timer = setTimeout(() => {
      try {
        child.kill("SIGKILL");
      } catch {
        // best effort
      }
      finish(false, `git timed out after ${timeoutMs} ms`);
    }, Math.max(1, timeoutMs));
    child.stdout?.on("data", (chunk: Buffer) => {
      stdout = appendBounded(stdout, chunk);
    });
    child.stderr?.on("data", (chunk: Buffer) => {
      stderr = appendBounded(stderr, chunk);
    });
    child.on("error", (err) => {
      finish(false, errorMessage(err));
    });
    child.on("close", (code) => {
      if (settled) return;
      finish(code === 0);
    });
  });
}

function git(
  dir: string,
  args: string[],
  timeoutMs = DEFAULT_GIT_TIMEOUT_MS,
): Promise<GitResult> {
  return gitWithEnv(dir, args, {}, timeoutMs);
}

function landingDirFor(mainDir: string, id8: string): string {
  const base = basename(mainDir) || "";
  const parent = mainDir === "" ? "" : dirname(mainDir);
  return join(parent, ".board-landings", `${base}-${id8}`);
}

function parseStatusPaths(output: string): string[] {
  const paths: string[] = [];
  for (const line of output.split(/\r?\n/)) {
    if (!line.trim()) continue;
    let rest = line.slice(3).trim();
    const arrow = rest.indexOf(" -> ");
    if (arrow >= 0) rest = rest.slice(arrow + 4).trim();
    const cleaned = rest.replace(/^"+|"+$/g, "");
    if (cleaned && !paths.includes(cleaned)) paths.push(cleaned);
  }
  return paths;
}

function linePaths(output: string): string[] {
  return output
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

async function fsStat(args: Args): Promise<unknown> {
  const path = argStr(args, "path");
  if (path === undefined) {
    return {
      ok: false,
      exists: false,
      is_dir: false,
      is_file: false,
      error: "path is required",
    };
  }
  try {
    const meta = await stat(path);
    return {
      ok: true,
      exists: true,
      is_dir: meta.isDirectory(),
      is_file: meta.isFile(),
    };
  } catch (err) {
    if (isNotFound(err)) {
      return { ok: true, exists: false, is_dir: false, is_file: false };
    }
    return {
      ok: false,
      exists: false,
      is_dir: false,
      is_file: false,
      error: errorMessage(err),
    };
  }
}

async function fsReadText(args: Args): Promise<unknown> {
  const path = argStr(args, "path");
  if (path === undefined) {
    return {
      ok: false,
      exists: false,
      is_file: false,
      content: "",
      error: "path is required",
    };
  }
  let meta;
  try {
    meta = await stat(path);
  } catch (err) {
    if (isNotFound(err)) {
      return { ok: true, exists: false, is_file: false, content: "" };
    }
    return {
      ok: false,
      exists: false,
      is_file: false,
      content: "",
      error: errorMessage(err),
    };
  }
  if (!meta.isFile()) {
    return { ok: true, exists: true, is_file: false, content: "" };
  }
  try {
    const handle = await open(path, "r");
    try {
      const buffer = Buffer.alloc(MAX_READ_BYTES);
      let total = 0;
      while (total < MAX_READ_BYTES) {
        const { bytesRead } = await handle.read(
          buffer,
          total,
          MAX_READ_BYTES - total,
          total,
        );
        if (bytesRead <= 0) break;
        total += bytesRead;
      }
      return {
        ok: true,
        exists: true,
        is_file: true,
        content: buffer.subarray(0, total).toString("utf8"),
      };
    } finally {
      await handle.close();
    }
  } catch (err) {
    return {
      ok: false,
      exists: true,
      is_file: true,
      content: "",
      error: errorMessage(err),
    };
  }
}

async function fsWriteText(args: Args): Promise<unknown> {
  const path = argStr(args, "path");
  if (path === undefined) {
    return { ok: false, path: "", error: "path is required" };
  }
  const content = argStr(args, "content") ?? "";
  const parent = dirname(path);
  if (parent && parent !== ".") {
    try {
      await mkdir(parent, { recursive: true });
    } catch (err) {
      return { ok: false, path, error: errorMessage(err) };
    }
  }
  try {
    await writeFile(path, content, "utf8");
    return { ok: true, path };
  } catch (err) {
    return { ok: false, path, error: errorMessage(err) };
  }
}

function landingLayout(args: Args): unknown {
  const mainDir = argStr(args, "main_dir") ?? "";
  const worktree = argStr(args, "worktree") ?? "";
  const id8 = argStr(args, "id8") ?? "";
  const landingDir = landingDirFor(mainDir, id8);
  const worktreeAgents = !worktree.trim() ? "" : join(worktree, "AGENTS.md");
  return {
    ok: true,
    landing_dir: landingDir,
    local_landing: join(mainDir, ".opencode", "landing.md"),
    main_agents: join(mainDir, "AGENTS.md"),
    worktree_agents: worktreeAgents,
    releasing_docs: join(mainDir, "docs", "releasing.md"),
    memory: join(mainDir, ".opencode", "memory.md"),
  };
}

async function gitIsRepo(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const res = await git(dir, ["rev-parse", "--git-dir"], timeoutMs);
  return { ok: res.ok, output: res.output };
}

async function gitHead(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const res = await git(dir, ["rev-parse", "HEAD"], timeoutMs);
  return { ok: res.ok, commit: res.stdout.trim(), output: res.output };
}

async function gitBranch(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const res = await git(dir, ["rev-parse", "--abbrev-ref", "HEAD"], timeoutMs);
  return { ok: res.ok, branch: res.stdout.trim(), output: res.output };
}

async function gitStatus(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const res = await git(dir, ["status", "--porcelain"], timeoutMs);
  return {
    ok: res.ok,
    paths: parseStatusPaths(res.stdout),
    output: res.output,
  };
}

async function gitCheckoutBranch(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const branch = argStr(args, "branch") ?? "";
  const force = argBool(args, "force");
  const res = force
    ? await git(dir, ["checkout", "-B", branch], timeoutMs)
    : await git(dir, ["checkout", branch], timeoutMs);
  return { ok: res.ok, output: res.output };
}

async function gitEnsureBranch(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const branch = argStr(args, "branch") ?? "";
  const current = await git(dir, ["rev-parse", "--abbrev-ref", "HEAD"], timeoutMs);
  if (!current.ok) {
    return { ok: false, branch, output: current.output };
  }
  if (current.stdout.trim() === branch) {
    return { ok: true, branch, output: current.output };
  }
  const refName = `refs/heads/${branch}`;
  const exists = await git(
    dir,
    ["show-ref", "--verify", "--quiet", refName],
    timeoutMs,
  );
  const res = exists.ok
    ? await git(dir, ["checkout", branch], timeoutMs)
    : await git(dir, ["checkout", "-b", branch], timeoutMs);
  return {
    ok: res.ok,
    branch,
    output: combineOutputs([current.output, res.output]),
  };
}

async function gitMergeBase(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const a = argStr(args, "a") ?? "";
  const b = argStr(args, "b") ?? "";
  const res = await git(dir, ["merge-base", a, b], timeoutMs);
  return {
    ok: res.ok,
    merge_base: res.stdout.trim(),
    output: res.output,
  };
}

async function gitCountCommits(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const base = argStr(args, "base") ?? "";
  const tip = argStr(args, "tip") ?? "";
  const range = `${base}..${tip}`;
  const res = await git(dir, ["rev-list", "--count", range], timeoutMs);
  const trimmed = res.stdout.trim();
  const valid = /^-?\d+$/.test(trimmed);
  const parsed = valid ? Number(trimmed) : undefined;
  return {
    ok: res.ok && valid,
    count: parsed ?? 0,
    output: res.output,
  };
}

async function gitDiffNameOnly(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const from = argStr(args, "from") ?? "";
  const to = argStr(args, "to") ?? "";
  const res = await git(dir, ["diff", "--name-only", from, to], timeoutMs);
  return {
    ok: res.ok,
    paths: linePaths(res.stdout),
    output: res.output,
  };
}

async function gitMergeApply(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const branch = argStr(args, "branch") ?? "";
  const squash = argBool(args, "squash");
  const res = squash
    ? await git(dir, ["merge", "--squash", branch], timeoutMs)
    : await git(dir, ["merge", "--no-ff", "--no-commit", branch], timeoutMs);
  return { ok: res.ok, output: res.output };
}

async function gitRebaseBranch(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const branch = argStr(args, "branch") ?? "";
  const onto = argStr(args, "onto") ?? "";
  const checkout = await git(dir, ["checkout", "--detach", branch], timeoutMs);
  if (!checkout.ok) {
    return { ok: false, output: checkout.output };
  }
  const rebase = await git(dir, ["rebase", onto], timeoutMs);
  const output = combineOutputs([checkout.output, rebase.output]);
  return { ok: rebase.ok, output };
}

async function gitConflictedFiles(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const res = await git(dir, ["diff", "--name-only", "--diff-filter=U"], timeoutMs);
  return {
    ok: res.ok,
    files: linePaths(res.stdout),
    output: res.output,
  };
}

async function gitAbort(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const mode = argStr(args, "mode") ?? "";
  if (mode !== "merge" && mode !== "rebase") {
    return {
      ok: false,
      output: "",
      error: "mode must be merge or rebase",
    };
  }
  const res = await git(dir, [mode, "--abort"], timeoutMs);
  return { ok: res.ok, output: res.output };
}

async function gitCommit(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const message = argStr(args, "message") ?? "";
  const res = await git(dir, ["commit", "-m", message], timeoutMs);
  return { ok: res.ok, output: res.output };
}

async function gitStashPaths(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const message = argStr(args, "message") ?? "";
  const paths = argStrings(args, "paths");
  const res = await git(
    dir,
    ["stash", "push", "-u", "-m", message, "--", ...paths],
    timeoutMs,
  );
  return { ok: res.ok, output: res.output };
}

async function gitCleanPaths(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const paths = argStrings(args, "paths");
  const outputs: string[] = [];
  const errors: string[] = [];
  for (const path of paths) {
    const tracked = await git(dir, ["ls-files", "--error-unmatch", "--", path], timeoutMs);
    if (tracked.ok) {
      const restore = await git(
        dir,
        ["restore", "--staged", "--worktree", "--", path],
        timeoutMs,
      );
      if (restore.output) outputs.push(restore.output);
      if (!restore.ok) {
        errors.push(`could not restore tracked path ${path}`);
      }
    } else {
      const full = isAbsolute(path) ? path : join(dir, path);
      let exists = true;
      let isDir = false;
      try {
        isDir = (await stat(full)).isDirectory();
      } catch {
        exists = false;
      }
      if (exists) {
        try {
          if (isDir) await rm(full, { recursive: true });
          else await unlink(full);
        } catch (err) {
          errors.push(`could not remove untracked path ${path}: ${errorMessage(err)}`);
        }
      }
    }
  }
  const result: Record<string, unknown> = {
    ok: errors.length === 0,
    output: combineOutputs(outputs),
  };
  if (errors.length > 0) result.error = errors.join("; ");
  return result;
}

async function gitMergeFfOnly(args: Args, timeoutMs: number): Promise<unknown> {
  const dir = argStr(args, "dir") ?? "";
  const commit = argStr(args, "commit") ?? "";
  const res = await git(dir, ["merge", "--ff-only", commit], timeoutMs);
  return { ok: res.ok, output: res.output };
}

async function gitWorktreeAddDetached(
  args: Args,
  timeoutMs: number,
): Promise<unknown> {
  const mainDir = argStr(args, "main_dir") ?? "";
  const id8 = argStr(args, "id8") ?? "";
  const head = argStr(args, "head") ?? "";
  const landingDir = landingDirFor(mainDir, id8);
  try {
    await mkdir(dirname(landingDir), { recursive: true });
  } catch {
    // best effort; git worktree add reports the real failure
  }
  const res = await git(
    mainDir,
    ["worktree", "add", "--detach", landingDir, head],
    timeoutMs,
  );
  return { ok: res.ok, path: landingDir, output: res.output };
}

async function gitWorktreeRemove(args: Args, timeoutMs: number): Promise<unknown> {
  const mainDir = argStr(args, "main_dir") ?? "";
  const landingDir = argStr(args, "landing_dir") ?? "";
  const outputs: string[] = [];
  const remove = await git(
    mainDir,
    ["worktree", "remove", "--force", landingDir],
    timeoutMs,
  );
  outputs.push(remove.output);
  let exists = true;
  let isDir = false;
  try {
    const meta = await stat(landingDir);
    isDir = meta.isDirectory();
  } catch {
    exists = false;
  }
  if (exists) {
    try {
      if (isDir) await rm(landingDir, { recursive: true });
      else await unlink(landingDir);
    } catch {
      // best effort cleanup
    }
  }
  const prune = await git(mainDir, ["worktree", "prune"], timeoutMs);
  outputs.push(prune.output);
  return { ok: true, output: combineOutputs(outputs) };
}

/**
 * Execute one fixed deterministic host operation and return its structured
 * JSON result (the exact shape reported as the callback `result`).
 */
export async function runHostOperation(
  operation: string,
  rawArgs: unknown,
  options: HostOperationOptions = {},
): Promise<unknown> {
  const args: Args =
    typeof rawArgs === "object" && rawArgs !== null && !Array.isArray(rawArgs)
      ? (rawArgs as Args)
      : {};
  const timeoutMs = options.timeoutMs ?? DEFAULT_GIT_TIMEOUT_MS;
  switch (operation) {
    case "fs_stat":
      return fsStat(args);
    case "fs_read_text":
      return fsReadText(args);
    case "fs_write_text":
      return fsWriteText(args);
    case "landing_layout":
      return landingLayout(args);
    case "git_is_repo":
      return gitIsRepo(args, timeoutMs);
    case "git_head":
      return gitHead(args, timeoutMs);
    case "git_branch":
      return gitBranch(args, timeoutMs);
    case "git_status":
      return gitStatus(args, timeoutMs);
    case "git_checkout_branch":
      return gitCheckoutBranch(args, timeoutMs);
    case "git_ensure_branch":
      return gitEnsureBranch(args, timeoutMs);
    case "git_merge_base":
      return gitMergeBase(args, timeoutMs);
    case "git_count_commits":
      return gitCountCommits(args, timeoutMs);
    case "git_diff_name_only":
      return gitDiffNameOnly(args, timeoutMs);
    case "git_merge_apply":
      return gitMergeApply(args, timeoutMs);
    case "git_rebase_branch":
      return gitRebaseBranch(args, timeoutMs);
    case "git_conflicted_files":
      return gitConflictedFiles(args, timeoutMs);
    case "git_abort":
      return gitAbort(args, timeoutMs);
    case "git_commit":
      return gitCommit(args, timeoutMs);
    case "git_stash_paths":
      return gitStashPaths(args, timeoutMs);
    case "git_clean_paths":
      return gitCleanPaths(args, timeoutMs);
    case "git_merge_ff_only":
      return gitMergeFfOnly(args, timeoutMs);
    case "git_worktree_add_detached":
      return gitWorktreeAddDetached(args, timeoutMs);
    case "git_worktree_remove":
      return gitWorktreeRemove(args, timeoutMs);
    default:
      return { ok: false, error: `unknown host operation: ${operation}` };
  }
}

import { describe, expect, test } from "bun:test";
import {
  SessionCredentialCache,
  createPromptHook,
  extractCredentialsFromMessages,
  parseBoardCredentials,
} from "../src/prompt.ts";
import { ROTATED_TOKEN, VALID_TOKEN } from "./fake-board.ts";

const URL = "http://127.0.0.1:8787";

describe("parseBoardCredentials", () => {
  test("extracts token and url from a dispatch prompt", () => {
    const text = `You can manage this board with:\nBOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL} board list\nBOARD_TOKEN=ignored`;
    expect(parseBoardCredentials(text)).toEqual({ token: VALID_TOKEN, url: URL });
  });

  test("strips a trailing slash from the url", () => {
    expect(parseBoardCredentials(`BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL}/ board get x`)).toEqual({
      token: VALID_TOKEN,
      url: URL,
    });
  });

  test("uses the fallback url when the prompt has none", () => {
    expect(parseBoardCredentials(`BOARD_TOKEN=${VALID_TOKEN} board list`, URL)).toEqual({
      token: VALID_TOKEN,
      url: URL,
    });
  });

  test("returns undefined without a url and without a fallback", () => {
    expect(parseBoardCredentials(`BOARD_TOKEN=${VALID_TOKEN} board list`)).toBeUndefined();
  });

  test("rejects tokens that are not exactly 64 hex chars", () => {
    expect(parseBoardCredentials(`BOARD_TOKEN=${"a".repeat(63)} BOARD_URL=${URL}`)).toBeUndefined();
    expect(parseBoardCredentials(`BOARD_TOKEN=${"a".repeat(65)} BOARD_URL=${URL}`)).toBeUndefined();
    expect(parseBoardCredentials(`BOARD_TOKEN=${"z".repeat(64)} BOARD_URL=${URL}`)).toBeUndefined();
    expect(parseBoardCredentials(`no credentials here ${URL}`)).toBeUndefined();
  });

  test("the last pair in the text wins (rotation)", () => {
    const text = `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL} old\nBOARD_TOKEN=${ROTATED_TOKEN} BOARD_URL=${URL} new`;
    expect(parseBoardCredentials(text)?.token).toBe(ROTATED_TOKEN);
  });

  test("prefers the fenced board-context JSON block over the prefix fallback", () => {
    const text =
      "```board-context\n" +
      JSON.stringify({ token: ROTATED_TOKEN, url: URL, card_id: "card-1", project_id: "proj-1" }) +
      "\n```\n" +
      `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL} board list`;
    expect(parseBoardCredentials(text)).toEqual({ token: ROTATED_TOKEN, url: URL });
  });

  test("the last valid board-context block wins (rotation)", () => {
    const text =
      "```board-context\n" +
      JSON.stringify({ token: VALID_TOKEN, url: URL }) +
      "\n```\n```board-context\n" +
      JSON.stringify({ token: ROTATED_TOKEN, url: `${URL}/` }) +
      "\n```";
    expect(parseBoardCredentials(text)).toEqual({ token: ROTATED_TOKEN, url: URL });
  });

  test("falls back to the prefix when the JSON block is malformed or invalid", () => {
    const malformed =
      "```board-context\n{not json}\n```\n" + `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL}`;
    expect(parseBoardCredentials(malformed)).toEqual({ token: VALID_TOKEN, url: URL });
    const badToken =
      "```board-context\n" +
      JSON.stringify({ token: "z".repeat(64), url: URL }) +
      "\n```\n" +
      `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL}`;
    expect(parseBoardCredentials(badToken)).toEqual({ token: VALID_TOKEN, url: URL });
  });

  test("uses the fallback url when a board-context block has none", () => {
    const text = "```board-context\n" + JSON.stringify({ token: VALID_TOKEN }) + "\n```";
    expect(parseBoardCredentials(text, URL)).toEqual({ token: VALID_TOKEN, url: URL });
    expect(parseBoardCredentials(text)).toBeUndefined();
  });
});

describe("SessionCredentialCache", () => {
  test("caches per session and rotation replaces the entry", () => {
    const cache = new SessionCredentialCache();
    expect(cache.observePrompt("ses-1", `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL}`)).toEqual({
      token: VALID_TOKEN,
      url: URL,
    });
    expect(cache.get("ses-1")?.token).toBe(VALID_TOKEN);
    cache.observePrompt("ses-1", `BOARD_TOKEN=${ROTATED_TOKEN} BOARD_URL=${URL}`);
    expect(cache.get("ses-1")?.token).toBe(ROTATED_TOKEN);
  });

  test("sessions are isolated and clear() drops one entry", () => {
    const cache = new SessionCredentialCache();
    cache.observePrompt("ses-1", `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL}`);
    cache.observePrompt("ses-2", `BOARD_TOKEN=${ROTATED_TOKEN} BOARD_URL=${URL}/`);
    cache.clear("ses-1");
    expect(cache.get("ses-1")).toBeUndefined();
    expect(cache.get("ses-2")?.token).toBe(ROTATED_TOKEN);
    expect(cache.get("ses-unknown")).toBeUndefined();
  });

  test("a prompt without credentials leaves the cache untouched", () => {
    const cache = new SessionCredentialCache();
    cache.observePrompt("ses-1", `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL}`);
    expect(cache.observePrompt("ses-1", "just a normal message")).toBeUndefined();
    expect(cache.get("ses-1")?.token).toBe(VALID_TOKEN);
  });
});

describe("createPromptHook", () => {
  test("records credentials from prompt admission events", async () => {
    const cache = new SessionCredentialCache();
    const hook = createPromptHook(cache);
    await hook({ sessionID: "ses-9", prompt: { text: `hi BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL} please work` } });
    expect(cache.get("ses-9")).toEqual({ token: VALID_TOKEN, url: URL });
  });
});

describe("extractCredentialsFromMessages", () => {
  test("scans recent messages once on cache miss and finds the latest pair", () => {
    const messages = [
      { type: "user", text: `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL} first dispatch` },
      { type: "assistant", content: [{ type: "text", text: "working" }] },
      { type: "user", content: [{ type: "text", text: `again BOARD_TOKEN=${ROTATED_TOKEN} BOARD_URL=${URL}` }] },
    ];
    expect(extractCredentialsFromMessages(messages)?.token).toBe(ROTATED_TOKEN);
  });

  test("finds a board-context block in a nested message shape", () => {
    const block =
      "```board-context\n" + JSON.stringify({ token: ROTATED_TOKEN, url: URL, card_id: "card-1" }) + "\n```";
    expect(
      extractCredentialsFromMessages([{ parts: [{ text: `${block}\nBOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL}` }] }])?.token,
    ).toBe(ROTATED_TOKEN);
  });

  test("tolerates varied message shapes and returns undefined when absent", () => {
    expect(extractCredentialsFromMessages([])).toBeUndefined();
    expect(extractCredentialsFromMessages([{ text: "hello" }, null, 42, "plain string"])).toBeUndefined();
    expect(
      extractCredentialsFromMessages([{ parts: [{ text: `BOARD_TOKEN=${VALID_TOKEN} BOARD_URL=${URL}` }] }])?.token,
    ).toBe(VALID_TOKEN);
  });
});

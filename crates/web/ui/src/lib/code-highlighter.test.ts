import { afterEach, describe, expect, it, vi } from "vitest";
import type { TokensResult } from "shiki";
import { GROWING_MS, highlight } from "./code-highlighter";

const THEMES = ["github-light", "github-dark"] as ["github-light", "github-dark"];
const text = (result: TokensResult) => result.tokens.map((line) => line.map((token) => token.content).join("")).join("\n");
const color = (token: TokensResult["tokens"][number][number]) => token.color ?? token.htmlStyle?.color;
/** Highlighted with colours, not the plain stand-in. */
const colored = (result: TokensResult) => result.tokens.flat().some((token) => color(token) && color(token) !== "inherit");

function highlighted(code: string, language = "rust"): Promise<TokensResult> {
  return new Promise((resolve) => {
    const now = highlight({ code, language, themes: THEMES }, resolve);
    if (now) resolve(now);
  });
}

afterEach(() => vi.useRealTimers());

describe("code highlighting", () => {
  it("highlights once, then answers from its cache at once", async () => {
    const code = "fn main() {\n    let answer = 42;\n}";
    const first = await highlighted(code);
    expect(text(first)).toBe(code);
    expect(colored(first)).toBe(true);
    expect(highlight({ code, language: "rust", themes: THEMES })).toBe(first);
  });

  it("shows a growing fence at once, highlighted as before with only its new lines plain, and catches up", async () => {
    // Longer than the prefix a fence is recognised by.
    const start = "fn grow() {\n    let first_value_with_a_long_name = 1;\n";
    await highlighted(start);
    const grown = start + "    let b = 2;\n    let c";
    let caughtUp: TokensResult | undefined;
    const now = highlight({ code: grown, language: "rust", themes: THEMES }, (result) => (caughtUp = result));
    expect(now).not.toBeNull();
    expect(text(now!)).toBe(grown);
    // The lines it had whole keep their colours; the new ones are plain for now.
    expect(now!.tokens[1].some((token) => color(token) !== "inherit")).toBe(true);
    expect(now!.tokens[2]).toEqual([expect.objectContaining({ content: "    let b = 2;", color: "inherit" })]);
    expect(caughtUp).toBeUndefined();
    await vi.waitFor(() => expect(caughtUp).toBeDefined(), { timeout: GROWING_MS * 10 });
    expect(text(caughtUp!)).toBe(grown);
    expect(colored(caughtUp!)).toBe(true);
  });

  it("highlights fences that merely begin alike separately, and tells each of them", async () => {
    const shared = "x".repeat(60);
    const results = await Promise.all([1, 2, 3].map((n) => highlighted(`// ${shared}\nlet n = ${n};`, "typescript")));
    expect(results.map(text)).toEqual([1, 2, 3].map((n) => `// ${shared}\nlet n = ${n};`));
  });

  it("falls back to plain text for languages it does not know", async () => {
    const result = await highlighted("whatever this is", "no-such-language");
    expect(text(result)).toBe("whatever this is");
  });
});

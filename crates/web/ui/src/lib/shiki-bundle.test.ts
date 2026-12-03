import { describe, expect, it } from "vitest";
import { bundledLanguages, createHighlighter } from "shiki";

describe("shiki bundle", () => {
  it("keeps the web bundle and adds Rust", async () => {
    expect(bundledLanguages.typescript).toBeDefined();
    expect(bundledLanguages.rust).toBeDefined();
    expect(bundledLanguages.rs).toBe(bundledLanguages.rust);
    const highlighter = await createHighlighter({ langs: ["rust"], themes: ["github-light"] });
    const tokens = highlighter.codeToTokensBase("fn main() {}", { lang: "rust", theme: "github-light" })[0];
    const keyword = tokens.find((token) => token.content.trim() === "fn");
    const plain = tokens.find((token) => token.content.includes("{"));
    expect(keyword?.color).toBeDefined();
    expect(keyword?.color).not.toBe(plain?.color);
  });
});

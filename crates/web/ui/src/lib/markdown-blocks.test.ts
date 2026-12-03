import { describe, expect, it } from "vitest";
import { parseMarkdownIntoBlocks } from "streamdown";
import remend from "remend";
import { incrementalBlocks } from "./markdown-blocks";

/** What Streamdown would show for the whole text: its blocks, the last repaired. */
function whole(text: string): string[] {
  const blocks = parseMarkdownIntoBlocks(text);
  if (blocks.length) blocks[blocks.length - 1] = remend(blocks[blocks.length - 1]);
  return blocks;
}

const DOCUMENT = [
  "## Heading\n\nA paragraph with **bold**, `code` and a [link](https://example.com).\n\n",
  "- one\n- two\n  - nested\n\n- loose item\n\n",
  "1. first\n2. second\n\n",
  "| a | b |\n|---|--:|\n| 1 | 2 |\n| 3 | 4 |\n\n",
  "```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n",
  "> quoted\n> still quoted\n\n",
  "Setext heading\n===\n\n",
  "Closing words with *emphasis* and a trailing **unfinished",
].join("");

describe("incremental markdown blocks", () => {
  it("splits every prefix of a growing message as a whole parse would", () => {
    const parse = incrementalBlocks();
    for (let end = 1; end <= DOCUMENT.length; end += 3) {
      const text = DOCUMENT.slice(0, end);
      expect(parse(text), JSON.stringify(text.slice(-40))).toEqual(whole(text));
    }
    expect(parse(DOCUMENT)).toEqual(whole(DOCUMENT));
  });

  it("repairs only the last block", () => {
    const parse = incrementalBlocks();
    const text = "Literal ** in an early paragraph.\n\nThe end, **bold";
    const blocks = parse(text);
    expect(blocks[0]).toBe("Literal ** in an early paragraph.");
    expect(blocks.at(-1)).toBe("The end, **bold**");
  });

  it("starts over when the text is not a continuation", () => {
    const parse = incrementalBlocks();
    parse(DOCUMENT);
    const other = "# Another\n\nmessage entirely\n\n- with a list\n\nand more\n\ntext";
    expect(parse(other)).toEqual(whole(other));
  });

  it("parses math and HTML spanning blocks whole", () => {
    const parse = incrementalBlocks();
    const text = "Intro\n\n$$\na = b\n\nc = d\n$$\n\n<details>\n\ninside\n\n</details>\n\nAfter\n\nMore\n\nEven more";
    for (let end = 1; end <= text.length; end += 2) {
      const prefix = text.slice(0, end);
      expect(parse(prefix)).toEqual(whole(prefix));
    }
  });
});

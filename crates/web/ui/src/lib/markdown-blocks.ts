// Splitting a streamed message into Markdown blocks, as Streamdown does, but
// without redoing the whole message on every frame.
//
// Streamdown repairs incomplete Markdown (remend) over the whole text and lexes
// the whole text into blocks whenever it changes: per streamed frame, a pass
// over everything said so far. A message only grows while it streams, and
// appending text can change only its last blocks, so earlier blocks are kept
// and only the end is lexed again. Repair goes to the last block alone: an
// unclosed fence, emphasis or link is necessarily there.
import { parseMarkdownIntoBlocks } from "streamdown";
import remend from "remend";

/** Blocks at the end lexed again; the rest are kept while text is appended. */
const TAIL = 4;
/**
 * Blocks Streamdown joins across their boundaries: display math and raw HTML
 * spanning blank lines. A kept prefix holding either is lexed whole again.
 */
const JOINS = /\$\$|^ {0,3}</m;

/** A parser for one message's text; it remembers that message's last split. */
export function incrementalBlocks(): (text: string) => string[] {
  let previous = "";
  let blocks: string[] = [];
  return (text: string) => {
    let next: string[] | undefined;
    if (blocks.length > TAIL && text.startsWith(previous)) {
      const keep = blocks.length - TAIL;
      let offset = 0;
      for (let i = 0; i < keep; i++) offset += blocks[i].length;
      const prefix = text.slice(0, offset);
      // Blocks are the lexer's raw text, so together they are the input,
      // unless the lexer normalized it (carriage returns).
      if (!JOINS.test(prefix) && blocks.slice(0, keep).join("") === prefix)
        next = [...blocks.slice(0, keep), ...parseMarkdownIntoBlocks(text.slice(offset))];
    }
    next ??= parseMarkdownIntoBlocks(text);
    previous = text;
    blocks = next;
    const last = next.length - 1;
    if (last < 0) return next;
    const repaired = remend(next[last]);
    return repaired === next[last] ? next : [...next.slice(0, last), repaired];
  };
}

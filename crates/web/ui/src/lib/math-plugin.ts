// Streamdown's math plugin, loading KaTeX only for messages with math.
// @streamdown/math imports KaTeX up front: the largest library in the
// transcript bundle, parsed on every page load for the rare message that uses
// it. Math is parsed as always; until KaTeX arrives it shows as written, and
// the messages holding it render again once KaTeX is there.
import { useEffect, useSyncExternalStore } from "react";
import remarkMath from "remark-math";
import type { MathPlugin } from "streamdown";

type Pluggable = MathPlugin["rehypePlugin"];

const remark: Pluggable = [remarkMath, { singleDollarTextMath: false }];
const options = { errorColor: "var(--color-muted-foreground)" };

/** Before KaTeX: math nodes stay as the TeX source. */
export const pendingMath: MathPlugin = {
  name: "katex",
  type: "math",
  remarkPlugin: remark,
  rehypePlugin: () => undefined,
};

let readyMath: MathPlugin | undefined;
let loading: Promise<void> | undefined;
const listeners = new Set<() => void>();

export function loadMath(): Promise<void> {
  loading ??= import("rehype-katex").then(({ default: rehypeKatex }) => {
    readyMath = {
      name: "katex",
      type: "math",
      remarkPlugin: remark,
      rehypePlugin: [rehypeKatex, options],
      getStyles: () => "katex/dist/katex.min.css",
    };
    for (const listener of listeners) listener();
  });
  return loading;
}

const subscribe = (listener: () => void) => {
  listeners.add(listener);
  return () => listeners.delete(listener);
};
const current = () => readyMath;

/** Whether `text` has math in the syntax the plugin parses. */
export const hasMath = (text: unknown) => typeof text === "string" && text.includes("$$");

/**
 * KaTeX's plugin once loaded, otherwise the pending one; loading starts when
 * `text` has math.
 */
export function useMath(text: unknown): MathPlugin {
  const ready = useSyncExternalStore(subscribe, current, current);
  const wanted = hasMath(text);
  useEffect(() => {
    if (wanted) void loadMath();
  }, [wanted]);
  return ready ?? pendingMath;
}

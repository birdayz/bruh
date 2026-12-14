import { useState, type ReactNode } from "react";

/** Bound the initial height of a tool card without a nested scroll area. */
export function CardPreview({ text, label, children }: {
  text: string;
  label: "error" | "task" | "output";
  children: (visible: string) => ReactNode;
}) {
  const [expanded, setExpanded] = useState(false);
  const first = text.slice(0, 200).split("\n").slice(0, label === "output" ? 5 : 3).join("\n");
  // Don't fill a row with available models after the actual error.
  const list = label === "error" && text.length > 120 ? first.indexOf(" (have:") : -1;
  if (first === text && list < 1) return children(text);
  const cut = first.lastIndexOf(" ");
  const preview = list > 0 ? first.slice(0, list)
    : first.length === 200 && cut > 150 ? first.slice(0, cut) : first.replace(/[\uD800-\uDBFF]$/, "");
  return (
    <>
      {children(expanded ? text : preview.trimEnd().replace(/\.$/, "") + "…")}
      <button type="button" className="text-button card-preview-toggle" aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
        {expanded ? "Show less" : `Show full ${label}`}
      </button>
    </>
  );
}

import { useEffect, useMemo, useState, type CSSProperties } from "react";
import { ChevronDownIcon, FilePenLineIcon } from "lucide-react";
import type { BundledLanguage, ThemedToken } from "shiki";
import { highlightCode } from "./ai-elements/code-block";
import { unifiedDiff, type FileDiff } from "@/lib/chat";

const DIFF_PREVIEW_LINES = 120;

const EXT_LANGUAGES: Record<string, BundledLanguage> = {
  ts: "typescript",
  mts: "typescript",
  cts: "typescript",
  tsx: "tsx",
  js: "javascript",
  mjs: "javascript",
  cjs: "javascript",
  jsx: "jsx",
  rs: "rust",
  py: "python",
  pyi: "python",
  go: "go",
  json: "json",
  jsonl: "json",
  yaml: "yaml",
  yml: "yaml",
  toml: "toml",
  sh: "bash",
  bash: "bash",
  zsh: "bash",
  css: "css",
  scss: "scss",
  html: "html",
  htm: "html",
  md: "markdown",
  markdown: "markdown",
  sql: "sql",
  c: "c",
  h: "c",
  cc: "cpp",
  cpp: "cpp",
  cxx: "cpp",
  hpp: "cpp",
  hh: "cpp",
  java: "java",
  proto: "proto",
  xml: "xml",
  svg: "xml",
  rb: "ruby",
  php: "php",
  swift: "swift",
  kt: "kotlin",
  zig: "zig",
  lua: "lua",
};

export function languageForPath(path?: string): BundledLanguage | null {
  if (!path) return null;
  const base = path.split("/").pop() ?? path;
  const lower = base.toLowerCase();
  if (lower === "dockerfile" || lower.startsWith("dockerfile.")) return "dockerfile";
  if (lower === "makefile" || lower === "gnumakefile") return "makefile";
  if (lower === "justfile") return "makefile";
  const dot = lower.lastIndexOf(".");
  if (dot < 0) return null;
  return EXT_LANGUAGES[lower.slice(dot + 1)] ?? null;
}

// Shiki fontStyle bitflags: 1=italic, 2=bold, 4=underline.
// oxlint-disable-next-line eslint(no-bitwise)
const isItalic = (s?: number) => Boolean(s && s & 1);
// oxlint-disable-next-line eslint(no-bitwise)
const isBold = (s?: number) => Boolean(s && s & 2);
// oxlint-disable-next-line eslint(no-bitwise)
const isUnderline = (s?: number) => Boolean(s && s & 4);

function DiffTokens({ tokens, fallback }: { tokens?: ThemedToken[]; fallback: string }) {
  if (!tokens) return <>{fallback}</>;
  if (tokens.length === 0) return <>{" "}</>;
  return (
    <>
      {tokens.map((token, idx) => {
        const htmlStyle: Record<string, string> = {};
        if (token.htmlStyle) {
          for (const [k, v] of Object.entries(token.htmlStyle)) {
            if (k !== "background-color" && k !== "backgroundColor" && k !== "--shiki-dark-bg") {
              htmlStyle[k] = v;
            }
          }
        }
        return (
          <span
            key={idx}
            className="dark:!text-[var(--shiki-dark)]"
            style={
              {
                color: token.color,
                fontStyle: isItalic(token.fontStyle) ? "italic" : undefined,
                fontWeight: isBold(token.fontStyle) ? "bold" : undefined,
                textDecoration: isUnderline(token.fontStyle) ? "underline" : undefined,
                ...htmlStyle,
              } as CSSProperties
            }
          >
            {token.content}
          </span>
        );
      })}
    </>
  );
}

function useSideTokens(source: string, language: BundledLanguage | null): ThemedToken[][] | null {
  const sync = useMemo(
    () => (language && source.length > 0 ? highlightCode(source, language)?.tokens ?? null : null),
    [source, language],
  );
  const [asyncResult, setAsyncResult] = useState<{ key: string; tokens: ThemedToken[][] } | null>(null);
  const key = language ? `${language}:${source}` : "";

  useEffect(() => {
    if (!language || source.length === 0) return;
    let cancelled = false;
    highlightCode(source, language, (res) => {
      if (!cancelled) setAsyncResult({ key, tokens: res.tokens });
    });
    return () => {
      cancelled = true;
    };
  }, [key, language, source]);

  if (!language || source.length === 0) return null;
  if (sync) return sync;
  return asyncResult?.key === key ? asyncResult.tokens : null;
}

/**
 * Colored, syntax-highlighted unified diff card shared by direct `edit`/`write`
 * tools and `script` file changes. Highlights removed lines as one document and
 * context + added lines as another, matching the TUI's `presentation_lines`.
 */
export function FileDiffView({
  diff,
  fallbackPath,
  defaultOpen = true,
}: {
  diff: FileDiff;
  fallbackPath?: string;
  defaultOpen?: boolean;
}) {
  const [open, setOpen] = useState(defaultOpen);
  const [expanded, setExpanded] = useState(false);
  const [copyState, setCopyState] = useState("");
  const titlePath = diff.path || fallbackPath || "file";
  const language = useMemo(() => languageForPath(titlePath), [titlePath]);

  const { removedSource, currentSource, rowSides } = useMemo(() => {
    const removedLines: string[] = [];
    const currentLines: string[] = [];
    const sides: ({ side: "removed"; index: number } | { side: "current"; index: number } | null)[] = [];
    for (const line of diff.lines) {
      const clean = line.text.endsWith("\r") ? line.text.slice(0, -1) : line.text;
      if (line.kind === "removed") {
        sides.push({ side: "removed", index: removedLines.length });
        removedLines.push(clean);
      } else if (line.kind === "added" || line.kind === "context") {
        sides.push({ side: "current", index: currentLines.length });
        currentLines.push(clean);
      } else {
        sides.push(null);
      }
    }
    return {
      removedSource: removedLines.join("\n"),
      currentSource: currentLines.join("\n"),
      rowSides: sides,
    };
  }, [diff.lines]);

  const removedTokens = useSideTokens(removedSource, open ? language : null);
  const currentTokens = useSideTokens(currentSource, open ? language : null);

  const visibleCount = expanded ? diff.lines.length : Math.min(diff.lines.length, DIFF_PREVIEW_LINES);
  const hasMore = diff.lines.length > DIFF_PREVIEW_LINES;
  const rawUnified = useMemo(() => unifiedDiff(diff), [diff]);

  let hunks = 0;
  return (
    <section className="diff-card" aria-label={`Changes to ${titlePath}`}>
      <div className="diff-card-header">
        <button
          type="button"
          className="diff-card-toggle"
          aria-expanded={open}
          onClick={() => setOpen((prev) => !prev)}
        >
          <FilePenLineIcon className="diff-card-icon" aria-hidden />
          <span className="diff-card-path" title={titlePath}>
            {titlePath}
          </span>
          <span className="diff-card-stats">
            <span className="diff-stat-add">+{diff.added}</span>{" "}
            <span className="diff-stat-del">−{diff.removed}</span>
          </span>
          <ChevronDownIcon className={`diff-card-chevron${open ? " is-open" : ""}`} aria-hidden />
        </button>
        <button
          type="button"
          className="text-button diff-card-copy"
          aria-label={`Copy changes to ${titlePath}`}
          onClick={async () => {
            try {
              await navigator.clipboard.writeText(rawUnified);
              setCopyState("Copied");
            } catch {
              setCopyState("Copy unavailable");
            }
          }}
        >
          Copy
        </button>
        {copyState && <span className="diff-copy-status" role="status">{copyState}</span>}
      </div>
      {open && (
        <>
          <div className="diff-viewport" tabIndex={0} aria-label={`${titlePath} diff`}>
            <div className="diff-table">
              {diff.lines.slice(0, visibleCount).map((line, idx) => {
                if (line.kind === "hunk") {
                  hunks += 1;
                  if (hunks === 1) return null;
                  return (
                    <div key={idx} className="diff-row diff-row-hunk">
                      <span className="diff-gutter-num" aria-hidden>
                        ⋮
                      </span>
                      <span className="diff-gutter-sign" aria-hidden />
                      <span className="diff-code">{line.text}</span>
                    </div>
                  );
                }
                if (line.kind === "summary") {
                  return (
                    <div key={idx} className="diff-row diff-row-summary">
                      <span className="diff-gutter-num" aria-hidden />
                      <span className="diff-gutter-sign" aria-hidden />
                      <span className="diff-code">{line.text}</span>
                    </div>
                  );
                }
                const clean = line.text.endsWith("\r") ? line.text.slice(0, -1) : line.text;
                const kindClass =
                  line.kind === "added"
                    ? "diff-row-added"
                    : line.kind === "removed"
                      ? "diff-row-removed"
                      : "diff-row-context";
                const sign = line.kind === "added" ? "+" : line.kind === "removed" ? "-" : " ";
                const sideInfo = rowSides[idx];
                const tokens =
                  sideInfo?.side === "removed"
                    ? removedTokens?.[sideInfo.index]
                    : sideInfo?.side === "current"
                      ? currentTokens?.[sideInfo.index]
                      : undefined;
                return (
                  <div key={idx} className={`diff-row ${kindClass}`}>
                    <span className="diff-gutter-num" aria-hidden>
                      {line.line ?? ""}
                    </span>
                    <span className="diff-gutter-sign" aria-hidden>
                      {sign}
                    </span>
                    <span className="diff-code">
                      <DiffTokens tokens={tokens} fallback={clean} />
                    </span>
                  </div>
                );
              })}
            </div>
          </div>
          {hasMore && (
            <button
              type="button"
              className="text-button diff-expand"
              aria-expanded={expanded}
              onClick={() => setExpanded((prev) => !prev)}
            >
              {expanded
                ? "Show fewer diff lines"
                : `Show all ${diff.lines.length.toLocaleString()} diff lines`}
            </button>
          )}
        </>
      )}
    </section>
  );
}

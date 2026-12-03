// Streamdown's code highlighting, replacing @streamdown/code's plugin.
//
// That plugin tokenizes a fence from scratch whenever its text changes. While
// a response streams, the open fence changes on every frame, so a long code
// block was re-highlighted sixty times a second: most of the browser's CPU
// during streaming went to Shiki. Here a growing fence shows its earlier
// highlighting at once, with only the newest lines plain, and is highlighted
// again at most every GROWING_MS. Fresh fences are highlighted one per task,
// newest first, rather than all in one, so a transcript full of code never
// blocks input and what is in view is highlighted first.
import type { CodeHighlighterPlugin } from "streamdown";
import {
  bundledLanguages,
  bundledLanguagesInfo,
  createHighlighter,
  type BundledLanguage,
  type ThemedToken,
  type TokensResult,
} from "shiki";
import { createJavaScriptRegexEngine } from "shiki/engine/javascript";

type Options = Parameters<CodeHighlighterPlugin["highlight"]>[0];
type Theme = Options["themes"][number];
type Highlighter = Awaited<ReturnType<typeof createHighlighter>>;

/** How often a fence that is still growing is highlighted again. */
export const GROWING_MS = 200;
/** Highlighted fences kept, most recently used last. */
const CACHE = 300;
/** A fence is recognised while it grows by its language and first characters. */
const PREFIX = 48;

const THEMES: [Theme, Theme] = ["github-light", "github-dark"];
const engine = createJavaScriptRegexEngine({ forgiving: true });
const aliases = new Map(
  bundledLanguagesInfo.flatMap((info) => (info.aliases ?? []).map((alias) => [alias, info.id] as const)),
);
const supported = new Set(Object.keys(bundledLanguages));
const resolve = (language: string) => {
  const name = language.trim().toLowerCase();
  return aliases.get(name) ?? name;
};
const themeName = (theme: Theme) => (typeof theme === "string" ? theme : (theme.name ?? "custom"));

const highlighters = new Map<string, Promise<Highlighter>>();
function highlighter(language: string, themes: [Theme, Theme]): Promise<Highlighter> {
  const key = `${language}|${themeName(themes[0])}|${themeName(themes[1])}`;
  let found = highlighters.get(key);
  if (!found) {
    found = createHighlighter({
      // Streamdown's theme type is Shiki 3's; the names and objects are the same.
      themes: themes as Parameters<typeof createHighlighter>[0]["themes"],
      langs: [language as BundledLanguage],
      engine,
    });
    highlighters.set(key, found);
  }
  return found;
}

const results = new Map<string, TokensResult>();
function remember(key: string, result: TokensResult) {
  results.delete(key);
  results.set(key, result);
  if (results.size > CACHE) results.delete(results.keys().next().value!);
}

/** The latest highlighted text of each fence that may still grow. */
const growing = new Map<string, { code: string; result: TokensResult }>();

type Job = {
  key: string;
  prefix: string;
  language: string;
  themes: [Theme, Theme];
  code: string;
  started: boolean;
  /** Who to tell. A grown fence's earlier askers show older text and are not told. */
  callbacks: Set<(result: TokensResult) => void>;
};
/** Jobs not finished, by exact text and by fence. */
const byKey = new Map<string, Job>();
const byPrefix = new Map<string, Job>();
const queue: Job[] = [];
let scheduled = false;

function schedule() {
  if (scheduled || !queue.length) return;
  scheduled = true;
  setTimeout(run, 0);
}

function run() {
  scheduled = false;
  // Newest first: the transcript renders top down and opens at its end, so
  // the last fences asked for are the ones in view, and a growing one is last.
  const job = queue.pop();
  if (!job) return;
  job.started = true;
  const code = job.code;
  highlighter(job.language, job.themes)
    .then((h) => {
      const language = h.getLoadedLanguages().includes(job.language) ? job.language : "text";
      const result = h.codeToTokens(code, {
        lang: language as BundledLanguage,
        themes: { light: themeName(job.themes[0]), dark: themeName(job.themes[1]) },
      });
      remember(job.key, result);
      growing.delete(job.prefix);
      growing.set(job.prefix, { code, result });
      if (growing.size > 32) growing.delete(growing.keys().next().value!);
      for (const callback of job.callbacks) callback(result);
    })
    .catch((error) => console.error("Could not highlight code:", error))
    .finally(() => {
      if (byKey.get(job.key) === job) byKey.delete(job.key);
      if (byPrefix.get(job.prefix) === job) byPrefix.delete(job.prefix);
      schedule();
    });
}

function cacheKey(code: string, language: string, themes: [Theme, Theme]) {
  return `${language}|${themeName(themes[0])}|${themeName(themes[1])}|${code}`;
}

/** `earlier`'s highlighting for the lines it had whole, the rest plain. */
function extend(earlier: { code: string; result: TokensResult }, code: string): TokensResult {
  const whole = earlier.code.lastIndexOf("\n") + 1;
  const kept = earlier.code.slice(0, whole).split("\n").length - 1;
  const plain = code
    .slice(whole)
    .split("\n")
    .map((line): ThemedToken[] => (line ? [{ content: line, offset: 0, color: "inherit" } as ThemedToken] : []));
  return { ...earlier.result, tokens: [...earlier.result.tokens.slice(0, kept), ...plain] };
}

/** Tokens for `code` now if known, else null and `callback` once they are. */
export function highlight(
  { code, language: requested, themes }: Options,
  callback?: (result: TokensResult) => void,
): TokensResult | null {
  const resolved = resolve(requested);
  const language = supported.has(resolved) ? resolved : "text";
  const key = cacheKey(code, language, themes);
  const cached = results.get(key);
  if (cached) {
    remember(key, cached);
    return cached;
  }
  const prefix = `${language}|${themeName(themes[0])}|${themeName(themes[1])}|${code.slice(0, PREFIX)}`;
  const earlier = growing.get(prefix);
  const grows = !!earlier && code.length > earlier.code.length && code.startsWith(earlier.code);
  const same = byKey.get(key);
  const pending = byPrefix.get(prefix);
  if (same) {
    if (callback) same.callbacks.add(callback);
  } else if (pending && !pending.started && code.startsWith(pending.code)) {
    // The same fence grew before its turn came: highlight the newer text.
    if (byKey.get(pending.key) === pending) byKey.delete(pending.key);
    pending.key = key;
    pending.code = code;
    pending.callbacks = new Set(callback ? [callback] : []);
    byKey.set(key, pending);
  } else {
    const job: Job = {
      key,
      prefix,
      language,
      themes,
      code,
      started: false,
      callbacks: new Set(callback ? [callback] : []),
    };
    byKey.set(key, job);
    byPrefix.set(prefix, job);
    const enqueue = () => {
      queue.push(job);
      schedule();
    };
    if (grows) setTimeout(enqueue, GROWING_MS);
    else enqueue();
  }
  return grows ? extend(earlier!, code) : null;
}

export const code: CodeHighlighterPlugin = {
  name: "shiki",
  type: "code-highlighter",
  supportsLanguage: (language) => supported.has(resolve(language)),
  getSupportedLanguages: () => [...supported] as BundledLanguage[],
  getThemes: () => THEMES,
  highlight,
};

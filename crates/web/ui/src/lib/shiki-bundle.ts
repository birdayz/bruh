// Shiki's web bundle plus Rust, which it leaves out. Vite aliases `shiki` here,
// so code blocks, diffs and Streamdown's fences share one language list
// without shipping the full bundle's hundreds of grammars.
import {
  createBundledHighlighter,
  createSingletonShorthands,
  guessEmbeddedLanguages,
  type BundledLanguageInfo,
  type DynamicImportLanguageRegistration,
} from "shiki/core";
import { createJavaScriptRegexEngine } from "shiki/engine/javascript";
import { bundledThemes } from "shiki/themes";
import { bundledLanguagesInfo as webLanguagesInfo } from "shiki/bundle/web";

export * from "shiki/bundle/web";

export const bundledLanguagesInfo: BundledLanguageInfo[] = [
  ...webLanguagesInfo,
  { id: "rust", name: "Rust", aliases: ["rs"], import: (() => import("shiki/langs/rust.mjs")) as DynamicImportLanguageRegistration },
];

export const bundledLanguagesBase = Object.fromEntries(bundledLanguagesInfo.map((i) => [i.id, i.import]));
export const bundledLanguagesAlias = Object.fromEntries(
  bundledLanguagesInfo.flatMap((i) => i.aliases?.map((a) => [a, i.import]) ?? []),
);
export const bundledLanguages = { ...bundledLanguagesBase, ...bundledLanguagesAlias };

export const createHighlighter = createBundledHighlighter({
  langs: bundledLanguages,
  themes: bundledThemes,
  // Shiki's JavaScript engine: no WebAssembly to fetch and compile first.
  engine: () => createJavaScriptRegexEngine({ forgiving: true }),
});

export const {
  codeToHtml,
  codeToHast,
  codeToTokensBase,
  codeToTokens,
  codeToTokensWithThemes,
  getSingletonHighlighter,
  getLastGrammarState,
} = createSingletonShorthands(createHighlighter, { guessEmbeddedLanguages });

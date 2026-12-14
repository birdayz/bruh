# UI dependency provenance

Installed from the live Vercel AI Elements registry with `shadcn@latest` on
2026-09-16. This uses actual current registry source, not lookalike components.

- AI Elements CLI latest: **1.9.0**
- shadcn CLI: **4.21.0**
- Upstream main at installation: `6a9d5b1822ffb10bba4bd97175f01edd7d8651cd`
- Registry: `https://elements.ai-sdk.dev/api/registry/{name}.json`
- Requested: context, conversation, message, reasoning, tool, prompt-input
- Transitive registry components are included beside these.
- React **19.3.0**, AI SDK **6.0.283**, Streamdown **2.6.0**, Vite **8.3.0**,
  Tailwind **4.3.3**. Exact dependency graph is in `package-lock.json`.

`model-selector` was added later by hand from upstream main `6a8870c5b99e77bcf812ffe0bba6c3fba8fbdb12`
(`packages/elements/src/model-selector.tsx`), adapted as its header says:
logos are bundled from models.dev (`licenses/MODELS-DEV-LOGOS.txt`) instead of
fetched at run time, and drawn as masks that `index.css` fills with each
vendor's brand colour (the text colour for xAI and unknown vendors).

`commit` was added the same way from the same revision
(`packages/elements/src/commit.tsx`), adapted as its header says: imports from
this repository's ui components, a "copied" file status, and timestamps relative
in minutes and hours as well as days. It uses shadcn's `avatar` (registry
`new-york-v4`, as the shadcn CLI writes it on 2026-12-13), unmodified. The model
picker sits on shadcn's `popover` (registry `new-york-v4`, 2026-12-13),
unmodified.

`agent` was added the same way from the same revision
(`packages/elements/src/agent.tsx`): imports from this repository's ui components;
an agent's tools are names (a subset of its creator's), so they are badges
rather than an accordion of schemas, and there is no output schema; the header
wraps the name in the agent's colour, start status and model details. The
card controls the shared inset and separators between starts, supplies the
expandable task without a heading, and shows tools inline with other settings.

`test-results` was added the same way from the same revision
(`packages/elements/src/test-results.tsx`): imports from this repository's ui
components, React's node type imported by name, reported zero durations
preserved, optional status icons on suite disclosures, and local semantic
colours for status icons and per-suite counts.

AI Elements source is **Apache-2.0**, not MIT. Its license was verified against
`https://raw.githubusercontent.com/vercel/ai-elements/6a9d5b1822ffb10bba4bd97175f01edd7d8651cd/LICENSE`.
`AI-ELEMENTS-LICENSE` preserves that revision's Vercel copyright/license notice
and includes the complete Apache-2.0 terms. Transitive shadcn/ui source retains
its separate MIT terms in the consolidated third-party notices.
The AI SDK supplies UI types; model calls remain in Rust's existing providers.

To update, rerun the registry installation explicitly, review the source diff,
run tests, and regenerate embedded assets. Do not fetch "latest" during cargo
build or runtime. UI development requires Node 22.12+ (Node 24 recommended).

```
npm ci
npm test
npm run build
```

`dist/` is checked in and embedded into bruh, including self-hosted fonts and
syntax-highlighting assets. No CDN is needed. Rust-only contributors can build
and test without Node. After UI edits, regenerate dist before building Rust.

Bundling policy: Vite maps the bare Shiki runtime import to the latest installed
Shiki's `bundle/web`, sharing one highlighter instead of embedding two complete
language catalogs. Unsupported languages render as plain text. The message
renderer registers a local Streamdown renderer for `chart` fences; Chart.js and
its date-fns adapter load only for complete, validated charts. Their dependency
notices remain available at `/licenses/charts.txt`. Complete third-party notices,
including Lucide/Feather, font OFL terms, AI Elements and locked dependency
licenses, are bundled at `/licenses/third-party-notices.txt`; bruh's own MIT grant
is at `/licenses/bruh-MIT.txt`. These two assets are generated copies of the
repository-root `THIRD_PARTY_NOTICES.md` and `LICENSE`, never independent notice
sources. The Vite build refreshes them and refuses stale dependency-lock digests;
review the consolidated notices whenever a dependency changes. Source notice
inputs and their provenance are documented in `licenses/README.md`.
Transcript rendering is split from the application shell
and preloaded after connection; streamed text is rendered at most every 32 ms and
other updates once per animation frame, with completed message blocks memoized.
`@streamdown/code`, `@streamdown/math` and `@streamdown/mermaid` are replaced by
local plugins (`src/lib`): throttled, scheduled Shiki highlighting on its
JavaScript engine, and KaTeX and Mermaid loaded on first use. `Shimmer` animates
with CSS instead of `motion`. Hashed assets are cached; private APIs are not.

## Reusable web widgets (experimental)

For an interactive frontend-only view, use the `widgets` tool (discover its
schema with `tools.describe("widgets")` inside script). Build a widget once,
publish it, then reuse its immutable ID with new JSON data. Use `list` before
rebuilding a widget that may already exist. Widget definitions and input
instances live on the server across chats and restarts.

- `publish`: `{action:"publish", path:"dist/index.html", title:"Sales dashboard"}`.
  The HTML file must be self-contained UTF-8, at most 4 MiB. Ordinary npm deps,
  React, TypeScript and CSS work: build with host bash/npm first. For example use
  Vite with `vite-plugin-singlefile`, `plugins: [viteSingleFile()]`, and
  `build: {rollupOptions: {output: {inlineDynamicImports: true}}}`. Do not run a
  permanent dev server, use CDN imports, reference separate assets or publish
  source JSX as if it were a build. See docs/web.md for a complete recipe.
- `render`: `{action:"render", id:"<published UUID>", data:{...}}`. This saves the
  JSON input (an object, at most 256 KiB) and posts the widget inline. Calling
  `await tools.call("widgets", {...})` inside script is enough: successful
  recorded calls render even without returning them. Keep render calls early in
  a script so the bounded audit can record them. Do not post a duplicate fence
  after a successful render. The small result references a saved input instance;
  it is not the HTML or the input echoed back to you.
- `list`: `{action:"list"}` returns saved widget IDs and titles.
- `preview`: `{action:"preview", instance:"<saved input UUID>"}` returns
  `local_preview_url` for inspection with the ordinary browser tool, plus a web
  preview link. Open the local file URL with `browser.navigate` and
  `fresh_profile:true` on the first action (or after `browser.close`). It needs no
  web login or copied account key. Use browser screenshots, text and real clicks
  to inspect and iterate; no custom browser automation harness is needed.
  The standalone web preview uses normal sign-in and does not create a chat or
  send model requests. Do not put the web access key in URLs or tool arguments.
  Local inspection files are private and disposable (32 files / 128 MiB limit).

Widget JavaScript runs only in an opaque sandboxed browser iframe, without bruh
APIs, tools, parent DOM access, external imports, fetch, workers or eval. Bundle
all dependencies, styles and media. To initialize, use:

```js
const data = await window.bruhWidget.ready;
// Render data using your bundled code. For plain DOM text use textContent,
// not innerHTML; input is data, never executable source.
```

Match the app: declare `:root { color-scheme: light dark }`, leave the page
background transparent, and style dark colours under
`@media (prefers-color-scheme: dark)`, which follows the app's light or dark
theme. A widget that declares no colour scheme is drawn on an opaque white page.
The same widget can also be shown in the session panel (`panel.set` with a
`widget` block, about 284 px wide). Patching displayable data updates it in
place. Use arrays for ordered data: object keys are unordered and reordering
keys alone triggers no input event. Keep nesting shallow and numbers finite;
input outside the wire limits can save successfully but leave the widget
unavailable.

For input updates, listen for `bruh-widget-input` and read `event.detail` (or
`window.bruhWidget.data`). The iframe automatically reports its height. Local UI
interactions are ephemeral; they do not call the agent or persist application
state. Do not claim that a widget can call tools or change server data.

An assistant message may also embed a stored definition with inline JSON input
using a fenced `widget` block, containing strict JSON only:

````markdown
```widget
{"id":"<published UUID>","data":{"items":[]}}
```
````

Prefer the render tool for computed/large data so the response need not repeat
it. Missing definitions or input instances are errors; use the saved original
build or explicitly publish a new version, never substitute unrelated code.

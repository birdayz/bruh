# bruh in your browser

A self-contained, ChatGPT-style interface served by the bruh binary. No editor
extension, SSH command, npm server, or cloud-hosted frontend is required.

## Start it

Use the usual provider credentials, such as `ANTHROPIC_API_KEY`:

```sh
bruh web --listen 127.0.0.1:7777 --cwd /home/you/Documents --provider anthropic/default
```

Open **http://127.0.0.1:7777**. The first run creates an owner-only access key:

```sh
cat ~/.bruh/web-token
```

Paste it into the sign-in screen. Keep it private: it grants access to the host's
tools and conversations. The browser receives an HttpOnly, SameSite cookie; the
key is not saved to localStorage or placed in a URL. `BRUH_WEB_TOKEN` can supply
a preexisting key instead (8–256 URL-safe characters).

The working directory belongs to the Linux host, never to the browser. It must
exist. The default is the directory where the server starts. Standard provider,
model, effort, context, skills, MCP, storage and tool-selection options apply.
The web frontend installs built-in file/shell tools, tasks, skills, compaction,
host-configured MCP and the native Firefox `browser` tool when Firefox is found.
The usual `--browser`, `--browser-profile`, `--browser-viewport`,
`--browser-headless` and `--no-browser` flags apply. Each conversation owns a
separate browser, started when a tool call needs it or when you open it from the
Browser pane; it does not drive the browser displaying the web UI. Every agent
the conversation creates gets its own. Personal profile selection remains an explicit
host-side action (see [the browser spec](specs/browser.md)). Desktop tools are not
installed.

## Keep it running

```sh
bruh service install --listen 127.0.0.1:7777 --cwd ~/Documents
```

This installs a systemd user unit, `bruh.service`, that runs the daemon. The
daemon serves this UI and the socket for `bruh --attach`. It restarts when the
`bruh` binary is replaced. `--linger` makes it start at boot and keep running
after logout. `--system` installs a system unit instead, which still runs as
you. API keys go in `~/.bruh/service.env` (mode 0600). See `bruh service --help`
and [the daemon spec](specs/daemon.md#running-as-a-service).

## Windows over Tailscale

On the Linux host (replace the example address with its actual Tailscale IP):

```sh
bruh web --listen 100.64.0.10:7777 --cwd "$HOME" --provider anthropic/default
```

On the Windows machine, with Tailscale connected, open:

**http://100.64.0.10:7777** (using the host's actual address)

Enter the same access key. That's it. Edge, Chrome or Firefox is the client.
Tailscale encrypts the network traffic even though the address starts with
`http://`. On an ordinary LAN, plain HTTP does **not** provide encryption.

To use the MagicDNS name instead of the IP, also pass:

```sh
--allow-host workstation:7777
```

Then use `http://workstation:7777`. A fully qualified hostname needs its own
`--allow-host workstation.<your-tailnet>.ts.net:7777`. Wildcard/public binds are
refused. Public hosting, reverse-proxy trust, TLS termination and per-user
isolation are not included. Everyone with the key shares one trusted host account.
**The workspace is not a filesystem sandbox.**

The Browser pane's video goes from the host's Firefox to your browser
directly, over UDP on the Tailscale or LAN address — no relay, nothing extra to
configure. Where UDP cannot get through, such as a reverse proxy, the pane uses
still frames over the same HTTP connection instead.

## Using the UI

- **New conversation** (Ctrl/Command+Shift+O) starts a chat in the selected
  project. Search and rename chats in the sidebar. Press Ctrl/Command+K to
  search, then Enter to open the first match or use the arrow keys to browse
  results. Escape clears the search.
  The host quietly proposes a concise name after useful conversation, not simply
  a clipped first message. A greeting may leave it unnamed; later task details can
  refine an automatic name. New input never waits for naming. Renaming or **Clear
  name** makes the name your choice and disables further automatic changes for
  that conversation, including after reopening.
- To switch between light and dark themes, open the **Workspace menu**
  at the bottom of the sidebar.
- **Fork** (the branch icon in the conversation header) opens an independent
  conversation from the root's committed history,
  even while a response or tool is running. The source keeps working. Unfinished
  streamed output, queued messages, unsent drafts and later results are not copied.
  Send your new thought in the fork's empty composer. Both conversations still
  share the same working files and external services; this is not a worktree or
  filesystem snapshot. Retrying a disconnected fork request opens the same fork,
  not another copy. If setup failed before publication or a request expired,
  retry reports that it cannot recover the original cutoff. **Start a separate
  fork request** explicitly clears that browser key; confirm **Fork and open**
  again to choose a new cutoff. The earlier request may already have created a
  saved fork, so this is not an automatic retry.
- When nothing is set up and there are no conversations, Home (`/`) shows
  provider setup instead of projects. If a configured provider stops working,
  bruh shows the error instead of reopening setup. Choose a provider
  to open the first conversation. Press Enter to accept a detected provider.
  Later, use **Providers → Set up** on Home to change the default. Keys entered
  here are stored on the host in `~/.bruh/credentials.json`, not in the browser.
- Home normally shows projects first. Pick a project to start work there, or its
  latest conversation to resume it. Below the projects, check each provider's
  default model, remaining subscription allowance and reset time, and each MCP
  server's state and tool count. **Refresh usage** checks again. **All** or the
  bruh wordmark returns home.
- Every project—the directory a conversation works in—has a tile with its own
  colour and shape. Pick one in the sidebar or on the home page to open its page:
  a new conversation there, with the project's conversations below the box. New
  conversations then start in that project. Projects come from existing
  conversations (also terminal ones); the server's `--cwd` is always one.
- The sidebar lists every conversation and stays up to date by itself, including
  conversations other tabs and terminals create, rename or continue. Tick **Only
  this project** below the search to see only the open conversation's project.
- **Dictate** with the microphone button or Ctrl-Space: words appear in the box at
  the caret while you speak, German or English, and nothing is sent until you
  send it. Enter stops and sends once the final text is in; Escape or the button
  stops. Recognition is the host's speech server's (`speech.server`, usually
  `whisper-server` on a GPU; `docs/specs/speech.md`, skill `bruh-speech`). Browsers
  only allow microphones on HTTPS or localhost, so over Tailscale open the
  HTTPS address (for example through `tailscale serve`), not `http://host:7777`.
- Responses stream as tokens arrive; Markdown, tables and code render incrementally.
- Expand **Reasoning** or a tool card to see reasoning and tool results.
- What a script sent to another agent or session is a card under the call: to
  whom, request or note, and whether it was answered or failed; open it for the
  message and the answer. A reply from an agent says which request it answers;
  **to #N** scrolls to that request's card when it is on the page.
- **Stop** (the Send button while a response runs and nothing is typed) cancels
  the response and interrupts tools. It cannot undo side effects. Type something
  (or attach, record browser steps or dictate) and the button sends it into the
  running turn instead; Escape in the box still stops (while dictating, the first
  Escape ends the dictation).
- **Try again** appears when a turn fails and explicitly sends the last message
  again, with a warning about repeating tool actions. Reconnect never silently
  retries a prompt.
- Recent transcripts are cached in this browser's IndexedDB: up to 20 chats,
  1,000 entries and 2 MiB per chat, with a 20 MiB total limit. Cached messages
  appear while reconnecting; sending stays disabled until the server responds.
  When the cache still matches, the server sends only missing transcript entries
  plus fresh live state. Otherwise it sends a fresh transcript window. The cache
  is disposable—the host keeps the complete journals—and signing out clears it.
  Conversation text is stored in the browser profile, so use a trusted profile.
- Click the model name or the reasoning control in the composer to pick a provider,
  search its models, and select a reasoning effort (or **Auto**). **Use model**
  applies the selection; dismissing the popover leaves the current settings alone.
  All three choices are saved for that chat and restored on reload. For a disabled
  provider, sign in if offered, or use **Providers → Set up** on Home.
  **Compact** makes room manually; automatic compaction is installed by default.
- In the model popover, **Subscription quota · View** reads the selected provider's
  reported allowances; **Refresh** explicitly requests an update. Kimi Code
  is supported when its existing credentials permit the read. Bars and percentages show **remaining** allowance. Quota is
  advisory: overlapping limits can apply, and stale/failed data is labeled.
  Opening quota does not change your model selection, spend inference tokens,
  or enable automatic polling.
- The context ring uses the provider's most recent measured input, not accumulated
  input spend. Hover, focus or tap for details. `—` means usage/capacity is not known yet.
- Attach images/files with the paperclip, drop them anywhere, or paste images into
  the composer. Up to ten files per message, 20 MiB per file. Upload errors preserve
  the draft so it can be retried.
- Images get inline previews, a larger preview dialog and a download link. The host
  normalizes them to JPEG (maximum 2048px) for the existing image-capable `read`
  tool; animations use their first frame. The chosen model must support vision.
- Other files are stored unchanged. The agent inspects text with `read`, and can
  use host tools such as `pdftotext` for PDFs. Arbitrary document formats are not
  guaranteed to be understood. Uploaded files live under `~/.bruh/web-uploads`;
  the initial shared quota is 1 GiB. Hosts can remove unused uploads manually.
- Copy buttons work on plain Tailscale HTTP using a clipboard fallback where
  necessary.
- The address bar names the open conversation (`/c/{id}`): bookmark it or open
  it in another tab to come back to that conversation, and use Back and Forward
  to move between the ones you opened.
- Light/dark preference stays in your browser and also applies to standalone
  widget previews. Draft text is kept in this browser's local storage until it
  is sent or you sign out. Reloading the page clears unsent file selections.

Chats live in the session store (`~/.bruh/sessions`). All sessions in the
configured store are listed in the sidebar, restoring each conversation's saved
workspace and provider when opened. Multiple tabs can watch the same conversation.
Closing a tab or losing the connection does not stop its work; reopening reconnects
to its live response. Opening a long conversation over a slow link takes longer but
is never cut short: the connection only counts as lost once nothing has arrived for
30 seconds (5 seconds before the server first answers). Another bruh process cannot write that same conversation
simultaneously: the browser shows **In use elsewhere** until that writer closes.
A server restart restores durable history and attachments, not in-flight work.
Partial text that was never committed to the journal may disappear after restart. Destructive chat deletion is intentionally not exposed.
Rename requires the default `sqlite-jsonl` store; `jsonl` has no mutable names.

### The Browser pane

When a conversation has a browser, **Browser** in the top bar opens it live: a
resizable pane beside the chat on a computer, a full-height sheet on a phone.
The pane is the browser of the agent whose conversation you are viewing: view
another agent and the pane shows its browser instead, or says it has none.
The button's green dot means that browser is running; amber means you are in
control of it.

- **Watching** costs the agent nothing: the page streams straight from the
  host's Firefox as video, headless or not, and falls back to still frames when
  the video cannot connect (the chip says *Live · frames*).
- **Take control** pauses the agent's browser actions — it is told the browser
  is yours and waits — and lets you click, type, scroll, paste, use the address
  bar, back, forward, reload and tabs. On a phone: tap to click, drag to scroll,
  pinch to zoom, long-press to right-click; tap a field to type into it (the
  keyboard opens as it would on the page; on an iPhone use **Keyboard**), and
  **Keyboard** for the special keys. **Return to agent** hands it back.
- **What you did is recorded** while you hold control and sent with your next
  message to that agent, so you can show instead of describe: the composer says
  how many steps will go, and the × discards them. Passwords, card numbers and
  codes are recorded as lengths, never values. **Private** stops recording
  until you turn it off, and the agent is told something is missing.
  **Mark** adds a note and a screenshot of the moment, even while the agent
  drives. Your message shows the steps as a card; the agent gets them as data
  it can reproduce from (a very long recording loses its middle).
- A colon command takes no steps along; they wait for your next message.

## Experimental widgets

Ask bruh to create an interactive widget and it can display it inline in the
conversation. A widget is a saved, immutable HTML build plus a JSON input object.
It can be reused with different data in other chats without regenerating its
code. Definitions live in `~/.bruh/web-widgets`; input instances live in its
`instances` directory. Both survive server restarts. Existing running chats need
to be reopened after updating the server to receive the new `widgets` tool.

Widgets run only in a sandboxed iframe in your browser. They have no bruh tools,
API access or access to the surrounding chat. Bundle npm dependencies, CSS and
images into the HTML: remote imports, separate assets, fetch, workers and eval
are blocked. Interactions such as sorting, filtering and chart controls are
local; refreshing resets them to the instance's original JSON input.

### Build once with ordinary npm dependencies

Use a normal project and a single-file production build. For example, a small
React widget (run these commands in a new widget project directory):

```sh
npm init -y
npm install react react-dom
npm install --save-dev vite vite-plugin-singlefile
```

Keep the generated lockfile with the source. `vite.config.mjs`:

```js
import { defineConfig } from "vite";
import { viteSingleFile } from "vite-plugin-singlefile";

export default defineConfig({
  plugins: [viteSingleFile()],
  build: { rollupOptions: { output: { inlineDynamicImports: true } } },
});
```

`index.html`:

```html
<!doctype html>
<html>
  <head><meta charset="utf-8"><title>Item list</title></head>
  <body>
    <div id="root"></div>
    <script type="module" src="/src.jsx"></script>
  </body>
</html>
```

`src.jsx`:

```jsx
import React, { useState } from "react";
import { createRoot } from "react-dom/client";

const data = await window.bruhWidget.ready;
function App() {
  const [query, setQuery] = useState("");
  const items = data.items.filter(item =>
    item.toLowerCase().includes(query.toLowerCase()));
  return <main>
    <input aria-label="Filter items" value={query}
      onChange={event => setQuery(event.target.value)} />
    <ul>{items.map((item, index) => <li key={index}>{item}</li>)}</ul>
  </main>;
}
createRoot(document.getElementById("root")).render(<App />);
```

Build with `npx vite build`. Publish through a bruh script call:

```ts
const saved = await tools.call("widgets", {
  action: "publish", path: "path/to/widget/dist/index.html", title: "Item list",
});
return saved; // {id, title}; retain the ID, not the HTML
```

Then display it whenever needed, without rebuilding:

```ts
await tools.call("widgets", {
  action: "render", id: "<saved UUID>", data: { items: ["Apples", "Pears"] },
});
```

No script return or follow-up assistant fence is required: successfully recorded
render calls appear outside the collapsed tool card. Use `widgets` with
`{action:"list"}` to discover saved IDs. Keep render calls early in long scripts
so they fit the execution audit's bounded recording. An assistant can also
reference the same build in a fenced `widget` block containing strict JSON
`{"id":"<saved UUID>","data":{"items":["Apples"]}}`.

### Inspect and iterate with the browser tool

Each render result includes a web preview link under `/widgets/instances/<id>`.
Inline widgets also have **Open preview**. It shows just the original widget and
input, not the chat UI; opening or reloading it never creates a conversation or
sends a model request. Normal web sign-in still applies.

For agent-side inspection without copying your web account key into Firefox:

```ts
const preview = await tools.call("widgets", {
  action: "preview", instance: "<instance UUID from render>",
});
await tools.call("browser", {
  action: "navigate", url: preview.local_preview_url, fresh_profile: true,
});
```

Then use the normal browser screenshot, text, click, scroll and input actions.
The empty profile imports no personal cookies and is discarded on close. If a
browser is already running with its normal profile, close it before requesting
`fresh_profile: true`. The local preview is an owner-only file with the same
saved build/input in an opaque iframe; widget code still has no network or bruh
API access. No custom Node/WebDriver harness, login-token sharing or development
server is needed. Rebuild/publish a new definition and render with the same data
to inspect changes; old previews keep their original code. Disposable inspection
files live under `web-widgets/previews` (32 files / 128 MiB); they may be removed
without deleting the original builds or input instances.

Within widget code, `await window.bruhWidget.ready` gives the input object.
`window.bruhWidget.data` holds the latest input, and `bruh-widget-input` events
carry it in `event.detail`. Treat that object as data, not HTML or JavaScript.
The iframe reports its height automatically (120–1600 pixels, scrolling beyond
that). Limits are 4 MiB per HTML build, 256 KiB per input, 256 definitions /
256 MiB of definitions, and 4,096 inputs / 64 MiB of input instances. The host
may manually remove unused files; referenced files then show as unavailable,
never silently change to another build. There is no automatic eviction.

## Build and development

### Preview the UI without a host

From the repository root, with Node 24:

```sh
cd crates/web/ui
npm ci
npm run demo
```

Open the [layout preview](http://127.0.0.1:5387/preview.html) to switch
between phone, tablet and desktop sizes while editing with hot reload.
The demo uses fictional data, needs no access key and never proxies to a bruh
host. To try it directly, start at [Home](http://127.0.0.1:5387/).
Use [a new chat](http://127.0.0.1:5387/c/new),
[a conversation with code](http://127.0.0.1:5387/c/chat0),
[a long thread with a diff](http://127.0.0.1:5387/c/long),
[multiple agents](http://127.0.0.1:5387/c/agents),
[messages between agents and sessions](http://127.0.0.1:5387/c/messages) or
[many projects](http://127.0.0.1:5387/?many) to check different layouts.
Try switching between projects with the sidebar expanded, then narrow the
window to phone width and check both themes. Reload to reset the sample data.
The demo does not run tools, upload files or sign in. For live requests
instead, `npm run dev` proxies to a host on port 7777.

Before merging web UI changes, run the unit tests and browser layout checks
from `crates/web/ui`. Install the matching browser once:

```sh
npm run test:layout -- --install chromium
npm run check
```

`npm run test:layout` runs just the browser check. It starts and stops its
own demo, compares both edges before and after the first message, opens
the drawer, panes, tool results and agent list, and shrinks the viewport
with a draft and files attached. To check another engine, replace `chromium`
with `firefox` or `webkit` in the install command, then run e.g.
`npm run test:layout -- firefox`.

### Embedded client

`just install` replaces the installed binary safely, but does not itself restart
an already-running web server. A host-configured install watcher may restart the
web service automatically; otherwise restart it to activate the updated binary.
Saved conversations receive the current tool set when reopened.

```sh
cargo build --release
```

Production assets are checked in and embedded at compile time. There are no runtime
asset paths and no frontend network dependency. For UI changes only (Node 24
recommended):

```sh
cd crates/web/ui
npm ci
npm run check
npm run build
cd ../../..
cargo build
```

The UI keeps npm, which ships with Node. TypeScript 7 (`tsgo`), Vite 8
(Rolldown) and Vitest already do the heavy work; pnpm and bun only install
faster. `package-lock.json` and the hoisted `node_modules` it produces also
feed the third-party notices: `licenses/collect-notices.mjs` reads the lock,
the notices record license paths under `node_modules/<package>`, and the
build refuses to run when the recorded lock hashes are stale. CI and release
builds never run Node; they embed the checked-in `dist`. Without Node,
`cargo test` checks the same lock hashes and checked-in notice sources, so a
`Cargo.lock` change that skips the notice refresh fails CI.

The UI uses the current Vercel AI Elements registry, installed with shadcn, including
Context, Conversation, Message, Reasoning, Tool, PromptInput, ModelSelector,
Commit, TestResults and Agent. Exact versions,
registry provenance and the bundling policy are in
[`crates/web/ui/UPSTREAM.md`](../crates/web/ui/UPSTREAM.md). Builds are locked and
never fetch "latest" implicitly. The browser's private streaming protocol does
not move provider calls into the JavaScript AI SDK.

## Verification

Rust tests are offline and use scripted providers and temporary stores. They cover
access checks, embedded assets, uploads/image delivery to the read tool, streaming,
usage, persistence, writer leases, cancellation, and cleanup. UI reducer tests
cover delta/final deduplication, stable completed blocks, context accounting and
attachment replay.

The Browser pane's server side is tested offline against a fake Firefox: browser
statuses on Watch, frames, streams, control and input through the RPCs, and
recorded steps riding with the next message. With a real Firefox installed,
these drive one end to end — WebRTC video checked pixel by pixel in a second
Firefox, takeover, recording, and handback through `Send`:

```sh
cargo test -p bruh-browser --test live_firefox -- --ignored
cargo test -p bruh-web --lib a_takeover_rides_along -- --ignored
cargo test -p bruh-web --lib widgets_live -- --ignored
# Also exercise the React widget built from the recipe above:
BRUH_WIDGET_LIVE_HTML=/absolute/path/to/widget/dist/index.html \
  cargo test -p bruh-web --lib widgets_live -- --ignored
```

Real-browser checks use the **embedded binary**, not Vite.
The current manual smoke test uses mock model responses; it is not a claim of
Windows-native or real-provider vision verification.

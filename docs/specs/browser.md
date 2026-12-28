# Browser

A Firefox the model can drive, over WebDriver BiDi. One tool, `browser`,
implemented in `crates/browser`.

Status markers: **implemented** — the code does this and there is a test.
**intended** — specified, not yet built.

---

## The profile, and why it is a copy

**implemented.** `:browser-profile` opens the same profile chooser in the
inline and tachyonfx terminal renderers; plain mode lists available profiles
and exact selection commands without importing.
The chooser shows names, paths and which profiles are in use, explains the
ongoing credential-copy authorization, and does nothing on cancellation.
`:browser-profile <source>` selects directly. Selection imports once and
authorizes fresh copies from that exact source on future browser launches. The
selected canonical source path is recorded in an owner-only `.bruh-source.json`
inside the base, staged and published atomically with the initial import.
Discovery happens only in the explicit source-selection flow, never at browser
launch. This is local credential access, not permission to move a
personal profile to another computer.

bruh can never open the profile someone browses with. **A Firefox profile is
single-writer** — held by an advisory lock for as long as a browser has it open,
and a second Firefox told to use it refuses to start. The **base profile** at
`~/.bruh/browser/firefox/default` holds the initial import and source selection.
Firefox never opens the base or source: each launch creates a unique private
profile from the source's current filtered contents and current session cookies.
It does not reuse the initial import's old authentication state. A custom base
`user.js` is still applied; the real profile's `user.js` is never imported.
Several bruh processes can launch independent snapshots concurrently under the
base's shared lock. No browser-lifetime global lock is needed.

Changes in a running browser last until it closes; they are never merged back
into the base or personal Firefox. Selecting a source again leaves already-open
browsers unchanged. Closing/reopening a browser gets fresh source state without
another import command. A missing, invalid or unreadable linked source fails the
launch with an actionable diagnostic; it must not silently fall back to stale
credentials or discover a different profile. Site-side session revocation and
reauthentication remain possible, including while a browser is open.

`:browser-profile --unlink` revokes future source access under the base lock,
leaving existing browser sessions and the original static import unchanged.
Unlinked/legacy bases retain static-snapshot behavior; they are never linked
implicitly. An absent base means a fresh, unsigned-in browser. Explicit profile
overrides name the base too. Source metadata is reserved: neither imports nor
runtime snapshots copy it from a source, and links are never followed recursively.

Import is staged before replacing the base. A per-base file lock coordinates
replacement (exclusive) with cloning (shared), only during those file operations;
concurrent clones are readers, and running browsers hold no base lock. A clone
must fail rather than silently omit an unreadable credential file. Import I/O
failures preserve the previous base; ordinary files disappearing from a live source
are skipped, while a SQLite capture that cannot be stabilized fails closed. Symlinks are
not followed, files are copied rather than hard-linked, and private directories
are owner-only. Importing a live real profile remains best-effort; closing the
source Firefox before importing is the reliable way to snapshot its databases.
The real profile moves ahead as its owner signs into new things, and merging two
profiles means deciding which side of a conflict is newer, which is a problem
nobody should try to solve when re-copying takes a minute.

### An empty profile for local inspection

On the first browser action, an agent may explicitly request `fresh_profile: true`
for local widget previews and other pages that need no imported sign-in. This
launches a new owner-only temporary Firefox profile without reading, cloning,
repairing or maintaining the configured base or its linked personal source.
No saved cookies, credentials or session data are imported. The profile belongs
to the ordinary browser process owner and is removed on close/teardown.

The choice lasts for that running browser, like headless and certificate mode;
changing it requires `close`. A crashed browser inherits its previous choice
when relaunched unless explicitly overridden. A deliberate close resets to the
normal configured profile unless the next action requests a fresh profile again.
The default remains unchanged, and an unreadable configured profile never
silently falls back to an empty one. This option grants less credential access,
not another way to select arbitrary personal profiles. It does not bypass website
sign-in: web preview pages still require normal bruh web login. Owner-only local
file previews need no web account credentials.

### Which profile

Discovery, in order of how strong a claim each has:

1. **A profile a browser is holding right now.** Whatever the files say, the one
   in use is the one its owner means. On the machine this was written against,
   twelve profiles had a `lock` symlink and eleven were stale — left by browsers
   that had crashed — so the pid in the symlink is checked for life rather than
   trusted.
2. `[InstallXXXX] Default=` from `profiles.ini`, the modern per-installation
   default. There is one section per directory Firefox has ever run from, so a
   machine with release, ESR and Nightly has three, pointing at three different
   profiles — which is why "the default profile" is not a question with one
   answer.
3. The legacy `Default=1`.
4. Whichever was written most recently.

`~/.mozilla/firefox`, `${XDG_CONFIG_HOME:-$HOME/.config}/mozilla/firefox`, and
the flatpak and snap homes are all searched, because a user with two packagings
has two sets of profiles that know nothing about each other. An unset, empty,
or relative `XDG_CONFIG_HOME` falls back to `~/.config` (XDG paths must be
absolute). `:browser-profile <name>` overrides the choice.

### What is copied

Inside `storage/` the rule is an **allowlist**, not a blocklist. Authentication
may live in cookies, localStorage (`ls`) or IndexedDB (`idb`); remembered account
identity in one store is not evidence of a valid session in another. Both durable
stores and origin metadata are copied. IndexedDB's external files are included:
structured-cloned values can reference blobs outside its SQLite database. This
can make snapshots substantially larger than the old localStorage-only copies;
there is no size cap that silently omits authentication data.

Site origins in `default` retain their exact directory names and origin
attributes, including container and partition identities. Legacy HTTP(S) site
origins in `permanent` are included too; chrome-privileged and extension origins
are not. Cache API (`cache`), Origin Private File System (`fs`), scratch storage,
archives and unknown stores are excluded. OPFS can hold arbitrary site data but
is not a supported authentication store; importing its potentially huge contents
implicitly is not justified. Neither copying container storage nor cookie
restoration flattens it into the default browsing context.

For recognized SQLite databases, copy the main file and any WAL/rollback journal
into owner-only staging, verify them against a second byte-for-byte source read,
and retry a changing or invalid capture at most three times. Nonempty WAL headers
and current-generation frame checksums are validated before opening SQLite, so a
corrupt WAL cannot silently fall back to an older main database. Old-generation
trailing frames in recycled WALs are ignored, matching SQLite's salt boundary;
a partial or corrupt current-generation frame fails conservatively. SQLite opens only
the staging files, validates them with `quick_check`, and backs up their committed
state into the destination database. Original WAL/SHM/journal sidecars are not
attached to the normalized database. In particular, committed WAL authentication
updates are not lost by copying only the main file, and source SHM files are never
created or updated by SQLite. Errors fail the staged import/launch rather than
silently omitting a database; diagnostics never include database values.

This is **not an atomic profile-wide snapshot**. Byte comparisons detect ordinary
same-size changes but cannot prevent every concurrent race, nor coordinate stores
with external IndexedDB blobs or recover authentication still only in Firefox's
memory. SessionStorage/tab state is intentionally not imported. Cleanly closing
the source browser remains the reliable capture path. Server-side expired or
revoked sessions and origin/container mismatches may still require re-login.

Also left behind: browsing history and its indexes — the agent has no business
reading where its owner has been — crash reports, telemetry, caches, installed
extensions and their data, and desktop application-handler associations. A
copied extension can open or select a tab the model did not ask for; copied
handler state can hand a URL to a desktop application outside the browser.

Three things must not be copied, for reasons that are not about size:

- **`lock` and `.parentlock`**, which would announce a browser that is not
  running.
- **`compatibility.ini`**, which is Firefox's downgrade protection. It records
  the version that last used the profile, and an older Firefox refuses to open
  it: *"This profile was last used with a newer version of this application.
  Please create a new profile."* Measured — the profile came from Nightly while
  the browser on `PATH` was the release build, and every navigation failed with
  that message and nothing else. Leaving the file out lets whichever Firefox
  opens the copy write its own.
- **Extensions and external-handler state.** Authentication belongs to the site,
  not to an extension or the desktop application Firefox might launch for a
  custom protocol. Neither is inside the browser tool's control. Add-on sync and
  updates are disabled too, so omitted extensions do not reinstall themselves.

Session-only cookies need a separate import: Firefox keeps them in
`sessionstore-backups/recovery.jsonlz4` while running, or `sessionstore.jsonlz4`
after clean shutdown, rather than in `cookies.sqlite`. Import reads the newest
of those two snapshots, extracts only cookies, and writes an owner-only sidecar
in the staged base. Tabs, history, closed windows, and older recovery backups
are never copied. A malformed current snapshot fails the import without
replacing the previous base; an older snapshot is not used as a fallback.

Each launch restores those cookies through BiDi before the first navigation,
without adding an expiry or making them persistent in Firefox's cookie DB.
**implemented.** As in Firefox's native session restore, an existing unexpired
persistent cookie wins over a saved session cookie with the same exact host,
name, path and default origin attributes. Domain-leading dots and different
paths remain distinct; an isolated container or partition cookie does not block
a default-store cookie. The first saved session cookie also wins over a later
duplicate of that identity. This guard reads only the already-normalized private
launch copy, never the personal source. Cookie DB schema 6–15 stores expiry in
seconds and 16–17 in milliseconds; an empty database (schema 0, no tables, as
Firefox leaves after discarding a corrupt one) holds no persistent cookie and
suppresses nothing. Other unknown schemas or unreadable cookie state fail with
a credential-free diagnostic rather than blindly overwrite it.
Expired persistent rows do not suppress restoration. The observation precedes
process startup: a persistent cookie expiring during launch can still be omitted
from saved-cookie restoration. This does not infer server-side session validity,
and a lagging saved cookie with no persistent collision may still be stale.
Domain, path, Secure, HttpOnly, and SameSite are retained. Container, private,
and partitioned cookies that cannot be represented safely in the default tool
context are skipped and counted in the import report, never flattened into the
default context. Cookie values never appear in diagnostics. Importing a live
profile is still best-effort: Firefox's recovery snapshot can lag behind login
or logout. Reimport replaces the sidecar, including removing cookies no longer
present in the latest snapshot.

Verified end to end: after a copy, bruh's browser loaded `https://github.com` and
the page's own `meta[name=user-login]` named the operator. The copy's
`cookies.sqlite` held the same 3227 cookies across the same 864 hosts as the
original, taken while a live browser had it open.

---

## What this is, in RFC 0003's terms

**implemented.** This is shape **C** from
[RFC 0003](../rfcs/0003-long-lived-sessions.md): a native tool wearing the
plugin-shaped interface. It implements `bruh_core::tool::Tool` and asks for
nothing else. The registry holds `Arc<dyn Tool>`, so the agent loop cannot tell
it from `bash`, and will not be able to tell it from a WASM plugin when there is
a host for one.

What the RFC rejected is still rejected: no guest owns a process, a socket, or a
handle that survives a call. The two decisions it insisted on are the two this
crate is built around.

**The host drains the socket.** A reader task pumps the WebSocket for the life
of the session, not only while a command is outstanding. Firefox sends console
entries and navigation events whenever it likes; a peer that reads only while
waiting for a reply fills the kernel buffer and blocks the browser mid-page.
The console buffer is a consequence of draining, not the reason for it.

**Cleanup is in `Drop`.** Cancellation in this codebase is a dropped future:
Escape drops the turn and nothing after the last await ever runs. So the process
group is killed by `Proc::drop`, which runs whether the call finished, failed,
or was abandoned. Firefox forks content processes, so the signal goes to the
group — killing the pid leaves the interesting half running.

---

## The session outlives the call

**implemented.** The browser starts on the first call that needs one and stays
open. A login, a dismissed cookie banner, a form half filled in, scroll
position, a focused input: all still true on the next call. Typing into a field
clicked in the *previous* call is the assertion the end-to-end test exists to
make.

Each agent, including root, owns a separate browser tool instance. Children
inherit only the startup configuration (binary, base profile, headless default,
viewport, screenshot directory and load timeout), never a running browser's tabs,
current tab, cookies, console, viewport changes or result-suppression caches.
The browser tool's agent-fork hook constructs only in-memory state: creating or
restoring an agent starts no process or task, clones no profile and creates no
directory. Root has the same lazy launch contract. The first action that needs
Firefox creates that agent's private profile clone and process; `close` affects
only that agent. Dropping the agent's last browser reference cleans up its
process and private profile without disturbing other agents.

Consequences that are deliberate:

- Escape cancels the command, not the session. The actor is not in the turn's
  future, so dropping the turn does not touch the browser — and the caller that
  gave up is swept from the pending table rather than remembered forever, which
  is also what stops its late answer being handed to whoever calls next.
- Nothing is started at registration. Launching Firefox for a session that
  never asks for a page would put a window on the user's screen uninvited.
- A window the user closes is noticed, not reported: `Client::is_closed` is
  exact — the actor holds the receiving end — and the next call starts a fresh
  browser rather than failing with something the model cannot act on.
- A browser that ended comes back **in the mode it was in** — headful stays
  headful, the certificate setting stays — unless the call asks for another.
  The configured default is for a first launch, not a relaunch: a window the
  user was watching that silently returns headless is a window that vanished.
- The relaunch is said, once, on the first result: that the previous browser
  ended, the reason the actor recorded when its socket stopped, and that its
  tabs and logins are gone. Without it, a login that no longer holds looks like
  the site's fault.

---

## Tabs

**implemented.** Everything acts on one tab, and the model is told when that
changes underneath it.

A click can open a tab — a login, a `target="_blank"`, a `window.open` — and
nothing about the screenshot that follows says so. So the session subscribes to
`browsingContext.contextCreated` and `contextDestroyed`, and a result that
follows a tab appearing says so in words. `tabs` lists what is open, `tab`
switches, and switching **pins the new tab's viewport**: the viewport is
per-context, so a tab that was never pinned has its own size and every
coordinate read off its screenshot would be wrong.

Two traps, both of which bit:

- **Subscribing replays what already exists.** Firefox emits `contextCreated`
  for every open tab at subscribe time, including the one about to be driven, so
  a fresh session heard about its own tab as if it had just opened. Everything
  reported before the session is bound is discarded, and the current tab is
  never reported as new whatever order events arrive in.
- **Nested frames are contexts too.** An iframe raises `contextCreated` and is
  not a tab. Only a context with no parent counts.

Every tab-scoped action accepts optional `tab`, the non-negative index printed
by `tabs`, defaulting to **0 on every call**. Selecting another tab does not
change that default. The index is resolved at call admission, and all input,
reads, readiness checks, refs, and output use that context. An out-of-range
index fails before any page action. If the action fails because its resolved
target is gone, that failure propagates without replaying input in another tab.
Closure after input and any requested readiness observation have succeeded
instead preserves the action result: the result reports any observed closure,
and subsequent location, element-list and screenshot collection are best-effort.
A permanent closed-context error during requested readiness still fails the call;
output-collection failures after successful input and readiness must not turn
that completed action into a failure and encourage a duplicate retry.
`tabs` and `close` are session-wide and ignore `tab`. `tabs` rejects `screenshot: true` because
there is no tab-scoped screenshot target; request `screenshot` with a tab index
as a separate action instead.

### Concurrent callers

One agent's scripts share its browser, and with it tab 0: a background script
and a foreground one (or the model's own calls) can drive the same tab at once.
The operation lock keeps each call whole, but nothing keeps a sequence of calls
together, so a script that navigates, sleeps and reads can read the page
another caller navigated to in between and never know.

A lock held for a script's lifetime would make one long scrape stall every
other browser call, the model's included, and a tab per script by default would
hide the page the model is looking at from the scripts it starts. The browser
instead **detects** the interference and refuses to act on it, and gives
scripts a way to stop sharing:

- Every call may carry `owner`, an opaque token. The script SDK sends one per
  script run on every page method; the model's direct calls carry none and
  count as one owner, `""`.
- Per tab, the browser records a generation, bumped whenever a call leaves the
  tab at a different URL or navigates it (`navigate`, `back`, `forward`,
  `reload`, `tab`), the owner of that change, and the generation each owner's
  last call left the tab at.
- A call with an owner whose last call on that tab saw an older generation,
  when the change since was made by someone else, fails before doing anything:
  the tab was moved to another URL by another script (or a direct call), so its
  page is not the one this script loaded. `navigate` and `tab` are never
  refused: they take the tab over. Neither is an owner's first call on a tab,
  nor a call without an owner.
- `new_tab` opens a background tab and answers its index (`{index, url,
  title, result}`), and the SDK's `browser.newTab(url?)` binds the page API to
  it as `tab(i)` does. A script that works alongside others uses its own tab
  and never conflicts. Indices are positional: closing an earlier tab shifts
  them.

State is per context, forgotten when the tab closes or the browser restarts;
at most 64 owners are remembered per tab. This is a check at call admission,
not isolation: a page can still change on its own between calls.

The legacy `action: "tab", index: n` remains a one-call way to activate and
inspect tab n; its `index` takes precedence over `tab`. It does not establish a
persistent target for later calls. Calls serialize target selection through
result construction, so concurrent calls cannot move focus underneath one
another. Screenshot and element-list deduplication are keyed by context, and
refs carry a document namespace so a ref read from one tab cannot act on an
unrelated element in another tab.

---

## Dialogs

**implemented.** An `alert()`, `confirm()`, `prompt()` or `beforeunload` blocks
every command in the browser until something answers it, and it is browser
chrome — no `input.performActions` can reach it. Left alone it is not a slow
session, it is a dead one: every later command times out.

So the actor answers it itself, the moment `browsingContext.userPromptOpened`
arrives, with `accept: true`, and records what the dialog said as console
output. The model sees the words; the session never wedges. That the *actor*
sends it matters — the caller is blocked behind the dialog, so the only thing
awake to answer is the thing draining the socket.

---

## Page focus

On session startup, when the browser opens on a single initial `about:blank`
tab, the session creates a fresh tab (`browsingContext.create`) and closes the
startup tab (`browsingContext.close`). Firefox's startup tab leaves chrome focus
in the address bar (making `document.hasFocus()` false on initial and
subsequent navigations) and commits `about:blank` as history entry 1 (making
`history.length` 2 after the first navigation). Replacing it with a fresh tab
moves chrome focus to the content browser and starts with an uncommitted blank
entry, so pages see `document.hasFocus() === true` from their first script
across navigations (without stealing OS focus in visible mode, since
`focusmanager.testmode` keeps Firefox's internal focus active) and
`history.length === 1` after the first navigation.

Input actions activate the call's targeted tab through `browsingContext.activate`
and request native content-window focus before resolving a ref or sending input.
Selecting `tab` does the same; read-only actions do not move focus. A page that
refuses script evaluation still allows coordinate input; tab-activation failures
are fatal, because input must not land in another tab. Firefox can otherwise
change `activeElement` and deliver trusted clicks and keys while
`document.hasFocus()` is false and no focus/blur events fire. A form that commits
on blur then keeps an edit locally without applying it.

The private launch profile sets `dom.disable_window_flip=false` so the content
window's native `focus()` can take focus from browser chrome. This one automation
requirement overrides a copied preference, including one in `user.js`; neither
the base nor the user's running profile is changed. No focus events are
synthesized and no application handlers are called directly. Text controls still
receive focus without a click, preserving editors that rebuild on mouse input.

Agent-generated input has deterministic, nonzero timing: pointer movement takes
100 ms, a click holds its button for 40 ms, and repeated clicks are separated by
80 ms. Typed characters hold their key for 20 ms and leave a 30 ms gap before the
next character. This gives event handlers time to run between input transitions;
it is not randomized human impersonation or a guarantee of site acceptance.
The protocol timeout includes the scheduled typing duration in addition to the
normal response budget, so a valid long edit is not abandoned halfway through.
Live-view key and pointer events retain the human's timing; forwarded text is
not artificially paced.

---

## A pointer action says what it landed on

**implemented.** `clicked (412, 318)` is equally true whether the click hit the
button, the cookie banner covering it, or nothing at all — and the model cannot
tell which from a screenshot that looks the same either way. The browser can:
`document.elementFromPoint` returns exactly what the click will land on, the
topmost element, overlays included.

So every coordinate click, hover and drag asks first — before the action,
because that is when the answer is true — and reports it:

```
clicked (412, 318) — on button#hit "press me"
clicked (412, 318) — on div#veil "cookie notice"
clicked (1270, 60) — nothing is at that point
```

The second line is the whole point. An overlay swallowing a click is the most
common silent failure in a coordinate-driven browser, and it used to read as
success. The third matters nearly as much: a model told only "clicked" will
click the same empty spot again.

One extra script per pointer action buys it. A page that will not answer gets no
line rather than a guess — the action still happened.

---

## Refs: addressing an element, not a pixel

**implemented.** A coordinate is a guess read off a screenshot. It survives
until the layout shifts four pixels, the window is a different size, or the page
re-renders between the screenshot and the click. `read_page` lists what can be
acted on, and every pointer action takes a `ref` instead:

```
button "Save" [ref_8ad219fe-4712c0ab-98df3210-60a3be41_0]
textbox "Search" [ref_8ad219fe-4712c0ab-98df3210-60a3be41_1] = "shoes"
combobox "Country" [ref_8ad219fe-4712c0ab-98df3210-60a3be41_2] = "Austria"
checkbox "Remember me" [ref_8ad219fe-4712c0ab-98df3210-60a3be41_3] (checked)
password "Password" [ref_8ad219fe-4712c0ab-98df3210-60a3be41_4] = (filled)
button "Continue" [ref_8ad219fe-4712c0ab-98df3210-60a3be41_5] (disabled)
button "deep button" [ref_8ad219fe-4712c0ab-98df3210-60a3be41_9] (in frame)
link "Terms" [ref_8ad219fe-4712c0ab-98df3210-60a3be41_11] (off-screen)
```

Each line is role, name, ref, value, state. The **name is the accessible name**,
resolved the way a screen reader resolves it: `aria-labelledby`, then
`aria-label`, then the `<label>` for the control — `for=` or wrapping — then
`alt`, then placeholder and title, then content, where an icon button's content
is its SVG `<title>` or its image's `alt`. That order is what makes
`<label for="email">Email address</label><input id="email">` come out as
`email "Email address"` rather than a bare `email`, and a checkbox inside its
label come out as `"Remember me"` rather than `"on"`. The **value is separate**,
after `=`: told `textbox "Ada Lovelace"` a model cannot tell the label from the
contents. Passwords and identifiable payment fields (card number, security
code, expiry and cardholder, including `autocomplete="cc-*"`, names as forms
number and join them, `cardNumber1`, `cvv2`, `cc_no`, `billingcard_number`,
`exp_month`, and a card's number, expiry and code in German, Dutch, French,
Spanish, Italian and Portuguese: `Kartennummer`, `Vervaldatum`,
`Code de sécurité`, `Código de seguridad`, `Validade`)
never expose values in the list or verified-edit results — these are
transcript lines. One rule, tested on a name split into words and as
written, with one test name for each of its terms; the live viewer's
recorder uses the same rule.
The list shows only `(filled)`; edit results show a sensitive-field marker.
Detection uses field metadata, not a guess from the entered value. Plain-text
extraction and content-derived accessible names also redact sensitive editor
contents, including open shadow roots and readable frames. This is text-output
redaction, not pixel masking: screenshots may still show visible payment fields. Disabled controls are listed and marked rather than
dropped, because a greyed-out "Continue" is information: the form is not done.

Coordinates stay, for what the DOM cannot address: a canvas, a transformed
element, a cross-origin frame. Both kinds end as a real click at a real point.

Five decisions carry this, and each has an easier wrong answer.

**A ref click is a real click.** The ref resolves to a point, and the ordinary
pointer sequence fires there. Calling `el.click()` instead is one line shorter
and reaches elements a user could not — it clicks straight through whatever
covers the element and reports success. That is the failure this whole design
exists to avoid, not a shortcut to take.

**A covered ref is refused, naming what covers it.** Resolution asks
`elementFromPoint` what is actually at the point, and an element from a
different subtree means something is on top:

```
ref_8ad219fe-4712c0ab-98df3210-60a3be41_0 (button "Publish now") is under div#notice — deal with that first,
or click by coordinate to go through it anyway
```

Nothing is clicked. The model dismisses the banner and proceeds, which it can
only do if it is told. An element reached *through* an iframe is not covered by
that iframe, and a wrapper containing the element is not covering it either.

**Refs and tool state live in a BiDi sandbox realm.** All tool-owned page
scripts (`read_page`, `readiness`, DOM settling, focus/scroll helpers, and the
injected-secrets `WeakSet`) evaluate inside Firefox's BiDi `"bruh"` sandbox
(`script.evaluate` with `target: { context, sandbox: "bruh" }`), using
Firefox's Xray access to the DOM and storing state on the sandbox's
`globalThis` rather than on the page's `window`. `Object.getOwnPropertyNames(window)`
in the page's main world sees zero tool globals. Only the user-facing `eval`
action and the compatibility preload run in the main world. Refs still live
across reads in that document's sandbox realm and keep their numbers:
issued refs include a random per-document namespace before the element's
number (`ref_<namespace>_<number>`); resolution refuses a ref from another
page or tab rather than letting its number address a different element. Copy the
entire ref returned by `read_page`, including its namespace; never shorten it to
just its element number. A navigation wipes it and an SPA re-render disconnects the element, which
is exactly when a ref should stop working — a selector kept on our side would
match some *other* element on the new page and click it confidently. And the
table persists across reads, so an element that is read again keeps the number
it had: re-indexing per read is what makes a previously issued ref mean something different
every snapshot, which is a trap for a model that read the list a turn ago.

**Frame offsets are accumulated.** A rect inside an iframe is relative to that
frame's viewport. Clicking it in the top-level frame's coordinates without
adding the frame's own offset lands somewhere else entirely — this is where ref
implementations quietly break, and one of the places a sign-in form lives.
Same-origin frames are read. Cross-origin frames are counted and reported
(`` [2 cross-origin frame(s) not listed — `text` reads them; click by coordinate
there] ``) rather than making the page look empty. The page cannot reach into
them, but the protocol can — see **Cross-origin frames** below — and `text` and
`scroll` do. `read_page` does not, on purpose: a ref is an index into a table in
one realm, and refs into another would need every ref action (click, form
input, focus, file upload, scroll-into-view, the batched fill) to carry a
browsing context and a frame offset. Until a site needs it, that is more
machinery than the coordinate fallback it replaces.

**Cross-origin frames are followed into their own browsing context.** The
same-origin policy binds page scripts, not the automation protocol: BiDi can
evaluate in any context, child frames included. The page hands over the one
thing it may about a frame it cannot read — `iframe.contentWindow`, which BiDi
serializes as `{"type": "window", "value": {"context": "<child>"}}` — and that
id is the target. A point is followed the same way the scroll scripts follow
it through same-origin frames and shadow roots; at a cross-origin frame it is
translated into the frame's coordinates (minus the frame's rect, border and
padding) and the search continues in the child, up to five deep. A frame is
named by its origin (`the frame (https://x.example)`), or its scheme when the
origin is opaque, because a `data:` URL is a whole document and `null` says
nothing. `eval` stays in the top document: a model's script targeting a frame
would need a way to name one, and none has been needed yet.

**A click goes where Firefox's own hit-testing reaches the frame.** Input sent
to a document is hit-tested from that document down, through every frame in its
process — which is how a person's click arrives — and stops at the `<iframe>`
of a frame in another process: sent to the tab, a click over a frame from
another site never reaches the button inside. Sent to that frame's own context,
it does. But a cross-origin frame from the *same* site shares its parent's
process (payments.google.com inside adsense.google.com), and input sent to its
own context is placed by Firefox's view of the frame, which ignores CSS
transforms above it: under a `transform` the click lands beside the frame and
reports success. Nothing a page can see says which process a frame is in, so a
click over a cross-origin frame asks the browser. A listener for trusted
pointer moves goes into the frame's document, in the tool's sandbox; two
instant moves onto the point — the first a pixel beside it, because a move to
where the pointer already is dispatches nothing — go to each document above the
frame, the tab first; the click goes to the first document whose moves the
frame heard, and to the frame's own context when none was heard or the frame
would not take the listener. The probe is a hover at the point about to be
pressed, and the listener is removed before the click.

**Open shadow roots are walked.** `document.querySelectorAll` stops at every
shadow boundary, and on a component-built site — anything in Lit or Polymer,
which is YouTube, Reddit and Salesforce among others — that is where every
control lives. The read walks the composed tree instead, so a component's
buttons are listed where the component is, and resolution crosses the same
boundary: `elementFromPoint` reports the *host* for a point inside its shadow
root, so containment for the coverage check is composed containment, or every
web component's button would be "under" its own component. Focus is checked
against the element's own root for the same reason — from the document's view,
the active element inside a shadow root is the host. `text` reaches in too,
appending each component's text after the body under `[in <my-widget>]`: the
reader loses where the component sat in the flow but keeps what it said, which
is what a question is about. Cross-origin frames follow, each read in its own
context under `[in frame https://x.example]` (up to 20 frames, five deep); one
that will not answer is `[in frame …: could not be read]`, and never costs the
page its text.

---

## The element list rides along

**implemented.** Naive refs are *slower* than the coordinates they replace:
read, act, the page re-renders, read again — two model round trips per
interaction where a coordinate click was one. Round trips are the whole cost; a
turn is seconds of model latency and a BiDi call is a millisecond.

So every action that could have changed the page comes back with a fresh
`elements:` list, taken after the settle, **when that list changed**. The model
rarely needs to ask. Silence means the list is the one it last saw, and the
tool's description says so explicitly — an unstated convention would just make
the model ask again.

The economics: a 30-element list is a few hundred tokens against roughly 1.5k
for a screenshot. Refs are the cheap payload *and* the exact one.

---

## Coordinates

**implemented.** Actions address CSS pixels in the viewport, origin top-left.
The default target viewport is 1280x800 (`BRUH_BROWSER_VIEWPORT` overrides) with
`devicePixelRatio` forced to 1. Rather than emulating a viewport inside a
mismatched window (which leaves `outerWidth`/`outerHeight` smaller than
`innerWidth`/`innerHeight`), `set_viewport` clears viewport emulation
(`browsingContext.setViewport` with `viewport: null, devicePixelRatio: 1.0`),
measures the window's chrome delta (`outer - inner`), and resizes the actual
client window through `browser.getClientWindows` + `browser.setClientWindowState`
(with `--width`/`--height` on launch as initial hint) so `outer = inner +
browser chrome`. When a window manager (such as a tiling compositor in headful
mode) constrains the window to a different size, the tool reads back the actual
`innerWidth` and `innerHeight` so screenshots, default coordinates, and
reported dimensions stay consistent.

The ratio is the load-bearing part. Screenshots must be the same size as the
coordinate space, or every click lands somewhere else: on a HiDPI screen the
default ratio makes the image twice the viewport, and a model clicking what it
sees at (800, 400) hits (400, 200). The advertised description states the size,
derived from the same value, so the model is never told a number that is not
true.

**`set_viewport` changes it at runtime.** `{"action": "set_viewport",
"viewport": "1920x1080"}` resizes the window (or pins `devicePixelRatio: 1.0`
and updates the observed size if constrained by the window manager), and the new
target becomes the one every later tab-targeted call pins, so a page can be checked at the
sizes users have (1080p, a laptop) without restarting the browser. Each side is
bounded to 320–2000, here and for `--browser-viewport`/`BRUH_BROWSER_VIEWPORT`
(an out-of-range environment value falls back to the default): below that no
desktop layout renders, and above it a provider could receive the screenshot
scaled: 2000 is the smallest edge any provider may fit images to
([core tools](core-tools.md#images)).
The screenshot is the coordinate space, so every click read off a scaled one
would land somewhere else. The size lasts for the session, including
across `close`; the startup value is only the default. The result says the new
size, because the description the model read at registration still names the
old one.

---

## Bounded page readiness

Navigation (`navigate`, `back`, `forward`, `reload`) observes document and DOM
readiness after starting the load, rather than treating the first load event as
the final page. Redirects replace the observed realm and restart the quiet
window; restoring a document from the back/forward cache restarts both quiet
and hydration grace, rather than reusing that document's earlier observation
age. Delayed hydration changes the existing DOM fingerprint. The default wait
requires an interactive document, meaningful-DOM stability, and a minimum
observation window (longer for empty pages). Automatic readiness also waits for
this top-level context's fetch/XMLHttpRequest activity to finish and remain quiet
for the DOM quiet window: asynchronous route guards must not present an old error
page or an empty shell as finished. BiDi observes these requests without wrapping
page APIs. Completion, failure/cancellation, document replacement and tab closure
release tracked work; unrelated contexts, images, fonts and beacons do not block.
An explicit visible `wait_for` condition remains decisive without request settling.
The existing observation deadline bounds long-polling or stuck requests and reports
`loading`, not a false successful empty page. It does not wait for general network
idle or ads to finish loading. This is a bounded heuristic, not proof that an
application will never change again.

Every navigation reports `readiness: ready`, `empty`, `loading`, or `redirecting`,
plus `timed_out` and elapsed milliseconds. `empty` means an interactive, stable
page with no visible text or controls, not an intermediate document silently
presented as a successful read. A timeout preserves the page and action result;
`loading` or `redirecting` explicitly tells the caller that it is not ready.
A timed-out explicit wait reports `last_observed_condition: matched`, `unmatched`,
or `unobserved`. A matching condition can still time out on document loading,
busy state or hydration grace, and on DOM quiet when the budget ends before the
condition has held for its grace (below); zero budget makes no observation.

Any tab-scoped action may specify `wait_for: {js: "…"}`, a JavaScript
expression evaluated in the page's own realm (where its globals live) before
each sample: truthy, a promise awaited, means matched; an exception means not
yet, so `window.g_listviews.items.data.length >= 30` can be written before the
global exists. A page that keeps its data in a variable changes no DOM a text or
selector condition could wait for, and DOM quiet arrives before the data does.
An expression that does not parse fails the call. It may also specify
`wait_for: {text: "…"}` (visible body text
contains the literal string, with no-break spaces — U+00A0 and U+202F — on
either side compared as plain spaces, the same normalization `text` applies)
or `wait_for: {selector: "…"}` (a CSS selector
matches a visible element in the top document, including open shadow roots).
Visibility excludes zero-opacity elements, transparent ancestors, skipped
`content-visibility: hidden` subtrees, and concealed descendants of closed
`details` (the first summary remains visible). Shadow content also participates
in meaningful-content detection and DOM stability. A busy body/main landmark
still vetoes readiness when `display: contents` removes its own box but its
composed descendants render text or controls.

Text extraction uses Firefox's native `innerText` for intact rendered element
subtrees, preserving its whitespace and CSS language transformations verbatim.
Open-shadow/slot boundaries and opacity exclusions require composing separate
subtrees. Bare text around those cuts has a conservative whitespace/casing
fallback rather than universally exact CSS rendering; uncommon transformations
there may not match the displayed literal. Prefer a visible-selector condition
when exact text at such a boundary is ambiguous. Extraction never wraps or
reparents live DOM nodes and never changes the selection.
Exactly one nonempty condition (`text`, `selector` or `js`) is required. Read-only actions wait before reading; mutating actions wait after
acting. `eval` always waits after running its script because arbitrary JavaScript
can mutate the page; viewport changes also wait after resizing. `timeout_ms` bounds readiness observation (0–30000 ms, default eight
seconds, or the configured load wait). This bounds DOM observation, not total
call duration: navigation/reload first wait for DOMContentLoaded through the
protocol, separately capped at 60 seconds; the browser startup and action itself
also precede observation. An explicit condition also requires an interactive,
non-busy, non-redirecting document and, normally, DOM quiet. **A page that
streams never goes quiet** — a multi-airport flight search appends offers for
half a minute after the first ones are visible — and waiting for quiet there
spends the whole budget on every call. So once the explicit condition has
matched without interruption for 1.5 seconds (the page clock, measured by the
same observation; a sample that does not match restarts it) the wait ends as
`ready` (or `empty`) while the DOM is still changing, and the readiness line
says so: `…; dom: still changing (wait_for matched for 1503 ms; more content
may still arrive)`. The caller named what it needs; DOM quiet is the heuristic
for when it has not. Automatic readiness without `wait_for` keeps requiring
quiet, because it has no condition to trust instead. Invalid selectors fail
clearly. If the condition is not met by the deadline, the result says so rather
than claiming success. Timeouts apply to each protocol read as well as the
polling loop.

A document being replaced can make one observation throw: a client-side
redirect right after load, or a framework that removes the root element and
puts it back. A document between roots is empty text, not an error, and an
exception thrown by the observation script itself is retried as a transition
until the deadline. It is reported, as the failure, only when no later sample
succeeded; a protocol failure (a closed tab, a dead transport) still fails at
once.

## Screenshots are the result, not a description of it

**implemented.** Actions that change the page return a fresh screenshot;
read-only ones (`text`, `eval`, `console`) do not. `"screenshot": false` opts
out, `true` forces one for tab-scoped actions. `tabs` rejects `screenshot: true`
rather than silently choosing a tab or ignoring the request.

For input actions **without `wait_for` or `timeout_ms`**, the automatic
screenshot-settling path waits for the page's meaningful DOM state to settle.
A watcher is armed *before* the action, fingerprints the visible text and
interactive state (including values, ARIA state, classes, focus and scroll), and
then waits until that fingerprint has stayed unchanged for 500ms. This catches
an SPA's synchronous loading state and extends the wait through the later render,
instead of photographing at an arbitrary 300ms boundary. A page that truly does
nothing pays the same bounded 500ms grace; continuous churn is capped at three
seconds. Two animation frames run after stability so the pixels agree with the
DOM. Without this, the screenshot can show the state before the click landed and
the model reads that as a click that did nothing and clicks again.

**And first the page load**, on that same automatic input-settling path,
because the most common thing a click does is load a new document. After an
input action without explicit wait options, the document's `readyState` is asked until it
says `complete`, up to eight seconds, before DOM stability is measured.
`readyState` rather than a `browsingContext.load` subscription because a
cross-document navigation replaces the window: mid-flight a script can fail
outright, and "cannot ask yet" is not "finished". The pre-action watcher is lost
with the old document, so the new one gets a fresh watcher after it loads.

Two load answers get two amounts of patience. `loading` waits to the deadline,
because the page said it was coming. A *failure* to answer buys three tries and
then stops — a failure is not evidence of loading, it is evidence that we cannot
tell, and giving it the same patience makes a page that will never answer cost
eight seconds on every single action.

Input with `wait_for` or `timeout_ms` instead uses the readiness-observation
path described above, **after the action**, and skips both automatic settling
steps. It accepts an interactive document rather than waiting for `complete`,
requires meaningful content (or the empty-document grace), DOM quiet, and any
explicit condition, and uses the requested observation budget instead of the
three-second churn cap or three-failed-load-observation rule. Each protocol
observation is bounded by the remaining budget. Only identifiable transient
realm-replacement errors are retried; missing tabs, ended sessions, invalid
selectors and other permanent errors fail the call. A deadline produces an
explicit readiness timeout report, not a claim that the condition succeeded.
This path does not add the automatic path's two-animation-frame paint wait:
DOM readiness is established before capture, but those extra paint frames are
not guaranteed. Browser startup and action/protocol-navigation time remain
outside the readiness budget.

Every screenshot is also written to `~/.bruh/screenshots/`. Filenames distinguish
process IDs and browser instances, and the result text names the path. That copy
is not redundant: the image never enters the session log (below), so the path is
what a human has afterwards.

**A frame the model has already seen is described, not resent.** One image per
action is the dominant cost of a browsing session, and an action that changed
nothing produces the same pixels — so an implied screenshot that fingerprints
identical to the last one sent comes back as *"unchanged, pixel for pixel, from
the last one"* and names the file instead. That is cheaper than the image and
says more than it would.

A screenshot the model **asked** for is always sent, identical or not: the
earlier copy may be long out of its context by the time it asks, and answering
"as you were" to a model that cannot see the previous frame is a lie by
omission. The fingerprint is FNV-1a over the base64 — not a checksum anyone else
has to agree with, since a collision costs one skipped screenshot rather than a
wrong answer.

That directory is swept once per browser start, dropping PNGs older than a week.
One file per action is hundreds of files a day, and a convenience for a human
that grows without limit stops being one. The sweep is best effort: an
unwritable screenshots directory is not a reason to refuse to drive a browser.

**Always the viewport, never the whole page.** BiDi will photograph the full
document, and it must not: a full-page image is taller than the viewport, so
every coordinate a model reads off it below the fold points somewhere else. The
screenshot is the coordinate space or it is a trap. Scrolling is how the rest of
the page gets seen.

---

## Images across the provider seam

**implemented.** `Done.images` and `Item::ToolResult.images` carry
`item::Image { media_type, data }`, base64 because that is what every provider
wants and what BiDi already hands over — decoding to re-encode would be work
done twice to reach the same string.

Each provider carries it the best way its API allows, and none may drop it
silently:

Where the API takes an image inside the tool result it belongs to, it rides
there; where it cannot, it follows as the next user part or turn, naming the
call it belongs to. Each provider's `README.md` says which, and why.

**Images are not written to the session log.** `Item::ToolResult.images` is
`#[serde(skip)]`. A screenshot is a megabyte of base64, the log is read by
humans and replayed by `--resume`, and a stale screenshot is worth less than the
line it would ruin — see RFC 0004 on what megabyte log entries did. What
survives a resume is the text, which names the file on disk.

---

## Nothing starts until the arguments are good

**implemented.** A call is resolved into a `Plan` — every argument checked,
every default applied, the button name turned into a number — before the
session is touched. A `click` with no `y` is refused without launching a 300MB
browser to reject it, and every argument rule is testable without one.

Two limits live there, and both exist because the model is the one filling in
the numbers: `type` takes at most 10,000 characters (typing is two key events
per character plus two timing pauses, so a pasted file is a payload of millions
of actions), and `click` at most 3 (a `count` of a million is a typo that would
hold the pointer for an hour).

---

## A failed screenshot does not undo the action

**implemented.** If the capture fails after a click, the result still reports
the click and appends `screenshot failed: …`. Reporting the *click* as failed
would invite the model to click again, and a second click is not a retry — it is
a second click. When the screenshot was the whole request, failing it fails.

The same rule covers the URL line: it comes from a script evaluated in the page,
and a page that will not run one still gets a result, because the action already
happened.

---

## Actions

**implemented.** `navigate`, `back`, `forward`, `reload`, `screenshot`,
`click`, `move`, `drag`, `type`, `key`, `scroll`, `text`, `eval`, `console`,
`close`.

- `type` without a ref follows native focus through frames and open shadow roots,
  targets the focused browsing context, and preserves the native caret and selection:
  Ctrl+A, a triple click or a caret move still governs the next input. It neither
  refocuses the control nor moves the caret to the end. It verifies the edit but
  does not retry it: an unchanged value does not prove that a selection was not
  consumed. It refuses to claim success when no editable control has focus.
  Coordinate clicks target the innermost cross-origin browsing context at the
  translated point, rather than silently dispatching only to the top tab.
  That includes a frame inside a closed shadow root (challenge widgets such as
  Cloudflare Turnstile mount there), which hit-testing from the page cannot
  see: when the page finds no frame under the point, any child browsing
  context the page cannot name is placed by its own `mozInnerScreenX/Y`, and a
  point inside it is sent there. Contract test: `tests/challenge_widget.rs`.
  With `ref`, it checks that the element
  is reachable, focuses it directly, types, then reads the control back. It does
  not click to focus: custom editors commonly rebuild themselves in a click
  handler and send the following keys somewhere else. If the value did not
  change, it retries once; if the requested text still cannot be observed, the
  action reports failure instead of claiming that dispatched key events mean
  text landed. A newline is Enter, because a model filling a form writes
  `one\ntwo` and the raw control character types nothing — and because pressing
  Enter is what `type` is *for*: it is how a search box is submitted.
  That makes two things about verification follow. Only the text after the last
  newline is verifiable, because the page may have submitted on the Enter and
  emptied the field; when the text ends in a newline there is nothing to verify
  and the result says the last key was Enter and what the field holds now,
  rather than reporting a successful submit as a failed edit. And text
  containing a newline is never retried: the retry existed for a framework that
  discards a whole edit, but pressing Enter twice sends two messages, and one
  send is recoverable where two are not.
- `key` takes one chord — `Enter`, `Tab`, `ctrl+l`, `shift+Tab` — and follows
  native focus to the innermost browsing context, including cross-origin frames
  and non-editable focused documents. It must not send a child's Ctrl+A or
  Backspace to the top-level document. An unaddressable focused child fails before
  sending input. A failure to resolve focus, including a script refusal or timeout
  in the top page, also fails before dispatch: missing evidence is not permission
  to redirect a child's keys to the top page. Modifiers are released in reverse
  order and every press is paired with a release: a modifier left down would be
  down for every later call in the session.
- `text` returns the page as plain text, cross-origin frames included (above),
  bounded at 8,000 bytes. Open shadow roots are read after the body; their own
  `<style>`, `<script>` and `<template>` elements and hosts that do not render
  are skipped, since `innerText` of an element that does not render is its raw
  source (a component's CSS). `filter: "main"` returns only the main content,
  as a reader mode does: the `main` landmark, else the one substantial
  `article`, else the body, without navigation, header and footer (an
  article's own are kept), sidebars, dialogs and fixed overlays (consent
  banners), hidden elements, controls, and elements named by consent and ad
  vendors' conventions (`consent`, `onetrust`, `ad-`, `cnx-`, …); open shadow
  roots inside it are read in place and frames not at all. It is a heuristic;
  when it finds nothing it returns the body's text. No-break spaces (U+00A0, and the narrow U+202F that
  French and some currency formats use) become plain spaces: a page that prints
  `2.459\u00a0€` looks like `2.459 €` and must match a regex written that way.
  Other characters are left as the page rendered them.
- `eval` evaluates a JavaScript expression with `awaitPromise`, so `fetch(...)`
  returns the answer rather than a promise. It is also the way out of the two
  things coordinates cannot do: `getBoundingClientRect()` to click an element
  exactly rather than by eye, and setting `.value` on a native `<select>`, whose
  option list is drawn outside the page where no click can reach it. Both are in
  the tool's description, because the model has to know them to use them.

  **The answer is plain JSON, not the protocol's `RemoteValue` tree.** A caller
  that returns an object means the object; handing back
  `{type, value: [[key, {type, value}], …]}` makes every caller wrap its script
  in `JSON.stringify`. Objects, arrays, `Map`s (keys as strings) and `Set`s (as
  arrays) nest as JSON, followed 32 levels deep. As in `JSON.stringify`, an
  `undefined` property is left out of an object and is `null` in an array.
  Unlike it, nothing is silently lost: `NaN`, `Infinity` and `-Infinity` are
  those strings, a `BigInt` its decimal string; `-0` is `0`. A `Date` is its ISO
  string and a `RegExp` its `/source/flags`. A repeated reference is written
  out again; a cycle is `"[circular]"`. A script that calls `JSON.stringify`
  itself on such data throws in the page (`cyclic object value`); that
  failure says to return the value instead. What JSON cannot hold is a short
  descriptor: an element `"[element a#home.nav]"`, a text node
  `"[text \"Hello\"]"`, a document `"[document]"`, a window `"[window]"`, a
  function `"[function]"` (likewise promises, symbols, errors and the rest).
  Nesting past 32 levels is `"[object]"` / `"[array]"` and marks the value
  truncated. Object keys keep the page's order, the order `Object.keys` and
  `JSON.stringify` give there (a `Map` its insertion order), in the model's line
  and in code's value alike, in every build: a script's author puts what matters
  first, the model's line is cut, and code can observe the order.

  The model reads `result: <value>` — a string as itself, unquoted, anything
  else as compact JSON — cut at 4,000 bytes with the usual truncation notice,
  then the `url:`/`title:` lines. **Code receives an object instead**
  (`Done::with_value`, [tools](tools.md#results)): a script's
  `tools.call('browser', {action: 'eval', …})` resolves to
  `{value, type, truncated, url, title}`, plus `readiness` when a readiness
  observation ran and `note` when something was cut
  ([what code receives](#what-code-receives)); the script SDK's
  `browser.eval(fn, arg)` resolves to `value` itself. `value` is the same plain
  JSON, unshortened up to 512 KiB serialized; `type` is the protocol type of the
  result, so `"undefined"` and `"null"` stay distinguishable. Past 512 KiB a
  string value is cut on a character boundary to fit and any other value is `null`;
  either way `truncated` is `true` and `note` says why, so the caller asks the
  page for less instead of parsing a fragment. The 4,000-byte model cut never
  reaches code. Like every explicit value, it is never journaled and never
  sent to a model.
- `read_page` lists what can be acted on. **The whole page by default**, with
  off-screen elements marked — clicking a ref scrolls it into view, so an element
  below the fold is as usable as one on screen, and listing only the viewport
  costs the model a scroll and a second read. `filter: "viewport"` narrows it.
  On-screen elements are listed first, followed by off-screen elements in
  document order. `filter: "focused"` limits the read to the nearest semantic
  container (dialog, form or landmark) around the deeply focused element, falling
  back to the main landmark or document when there is no focused container.
  `root_ref` instead reads that element and its descendants, including readable
  frames and open shadow roots; a missing or disconnected root is refused.
  Explicit reads are paginated: `max_items` is 1–200 (default 200). Each
  result explicitly reports `truncated: true/false` and `next_cursor` (null on
  the last page). An incomplete result gives a `next_cursor` for `read_page`
  with `cursor` (and
  optionally `max_items`), without repeating the scope arguments. A cursor walks
  the original snapshot, not a fresh slice of a changing list, so refs and order
  remain stable across pages. A new explicit read replaces that snapshot; DOM
  changes, navigation or a different tab make its cursor invalid or stale and
  the result asks for a fresh read. Automatic action lists remain capped at 60;
  they neither replace an explicit snapshot nor advertise an unusable cursor.
  Ref numbers are never recycled within a document, including on large pages.
- `form_input` sets a field, checkbox, radio, `<select>` or contenteditable
  editor **and fires the events the page receives from a user**. Text controls
  are focused and selected directly, then receive real keyboard input rather
  than a `.value` assignment or a focus click. Readback never dispatches a
  synthetic `change`: text inputs commit their native `change` on blur, while
  contenteditable editors receive keyboard/input events without an invented
  form-control event. Custom editors have no useful `.value`, controlled
  framework fields can ignore assignments, and click-time rerenders can discard
  subsequent keys. The value is read back after the page
  reacts and a dropped edit is retried once — unless the value contains a
  newline, which is never retried, because a composer that sent on it would
  send again. A mismatch is reported as failure,
  with the observed value, rather than as successful typing. A newline is
  **Shift+Enter**, not Enter: setting a field's value is not submitting it, and
  in a chat composer Enter sends and clears, so a multi-paragraph value typed
  with plain Enter arrives as one submission per paragraph and leaves only the
  last one in the box. Shift+Enter is a line break in a `<textarea>`, in a
  contenteditable, and in every composer that tells the two apart. `type` keeps
  Enter — there the keystroke is the point. A single-line `<input>` is refused
  before a key is sent: Firefox drops the newline *and* submits the form around
  the field, so there is no half-typed value worth describing and no submission
  to undo, and the refusal names the two ways to say what was meant. Two kinds
  of input take no keystrokes at all. **Pickers** — `date`, `time`, `month`,
  `week`, `datetime-local`, `range`, `color` — get their value set directly, in
  the input's own format, through `HTMLInputElement.prototype`'s setter: a
  React-controlled input overrides `value` on the instance to watch for changes,
  and an assignment through that override is one it has already seen. A value
  the input cannot hold would silently clear it, so the old value is put back
  and the refusal says what the input takes (`YYYY-MM-DD`, `#rrggbb`). **File
  inputs** get `input.setFiles`, the protocol's one way in: a page cannot assign
  `.files`, and a click opens a native dialog no protocol reaches, behind which
  the session would sit until someone with a mouse came along — so a `click` on
  a file input is refused and points here. The value is a path or a list of
  paths, resolved against the tool's working directory and required to exist,
  because the browser resolves nothing against our directory and fails inside
  itself with less to say. The files are handed over in the browsing context
  that owns the element — a ref listed `(in frame)` is in a same-origin frame's
  document, and the protocol resolves an element in no other context. The
  protocol fires `input` and `change`; nothing is fired on top. A value the
  control cannot take — an option a `<select>` does not have, a date in the
  wrong format — is a refusal that names what it does
  take, without the "read the page again" advice a stale ref gets: the element
  is fine, the value is not. Everyone else splits the same way
  from the other side: Playwright's `fill` and `browser_type`, and Chrome
  DevTools MCP's `fill`, set the value without key events at all and submit only
  on an explicit `submit`/`submitKey`, and Anthropic's browser toolset has no
  fill member — `type` is "a literal string at the current focus" and Enter is a
  separate `key`. WebDriver BiDi has no `insertText` and this spec rejects
  `.value`, so Shift+Enter is the keyboard-only way to get `fill`'s literal
  newline. A boolean ticks or
  clears a checkbox — `"false"` as a string is truthy and would tick a box the
  model asked to clear, which is why the value crosses as typed JSON.
- `form_fill` takes `fields: [{ref, value}, …]` and sets a whole form in one
  call. One field per call is one model *round trip* per field, and a login is
  three — which made filling a form the most expensive cheap thing the tool did.
  It stops at the first field it cannot set and reports what it managed before
  that, because a model that does not know which half of the form is filled
  cannot decide what to do next.
- `scroll_to` brings a ref into view without touching it.
- `scroll` is measured on **the scroller under the pointer**, not on the page:
  a wheel goes to whatever is under it, and when that is a chat's message list
  or a same-origin frame, the list moving is the success and the page standing
  still is not a failure. The scroller is the innermost scrollable ancestor of
  the element at the point — through frames and open shadow roots — or the page
  when nothing nearer scrolls, and the result names it: `the page is now at
  y=500`, `div#messages is now at y=90`, `the frame is now at y=9`. Over a
  **cross-origin frame** it is measured in that frame's own context, and named
  by it: `the frame (https://x.example) is now at y=600`, `div#feed in the frame
  (https://x.example) …`, `the frame (https://x.example) did not move: already
  at the bottom`. Measuring the top document there was the bug this replaced: a
  page exactly one viewport tall, holding one full-viewport frame, reported
  "the page did not move: already at the bottom" about a page the pointer was
  not over. The wheel itself is **dispatched to the frame's context** at the
  translated point: sent to the tab, Firefox never delivers it to an
  out-of-process frame — headless or not, the frame sees no `wheel` event at
  all — and a page that handles its own wheel needs the real event. The tab is
  the fallback for a browser that refuses to target a child. If the frame's
  position cannot be read at all, the result says exactly that — `the point is
  over a cross-origin frame (…) whose scroll position could not be read` —
  rather than reporting anyone else's edge. The position
  is polled for up to 400ms rather than read straight back — a wheel event is
  handled asynchronously, and reading immediately reports a page that moved as
  one that did not. When the wheel moved nothing, the scroller is **scrolled
  directly** by the same amount and the result says so: an extension can eat
  wheel events — Tridactyl does, in a profile copied from the user's, and the
  wheel reached the page with its `deltaY` intact while nothing moved — and a
  page that runs its own scrolling may ignore a synthetic wheel. The intent was
  "move this by that much", which needs no wheel. Only when that moves nothing
  either is it reported as an edge: `the page did not move: already at the
  bottom`. The old advice — "something under that point took the scroll, so try
  another point" — was wrong in every one of these cases.
- `tabs` lists open tabs with their URLs, marking the last targeted one;
  `tab` takes the index it printed for one call. Every tab-scoped action can
  instead take `tab: index`, with omitted `tab` always targeting index 0.
- `console` returns what the targeted tab and its descendants logged since the
  last check for that tab, and empties only that tab's buffer. Recording starts
  with the session's first check, which says that earlier output was not
  recorded (see Browser compatibility). Bounded at 200 entries, newest kept, each line capped. An entry the
  browser formatted no text for — `console.error({a: 1})` — falls back to its
  arguments rather than reporting a blank line. Uncaught exceptions arrive here
  too, which is the point.
- `close` is the one action that works without a browser: starting Firefox in
  order to shut it down would be absurd.

Unknown arguments are refused rather than ignored — `delta` instead of `delta_y`
would otherwise scroll by nothing and report success.

### What code receives

The model reads each action's text. Code — a `script`'s nested call — receives
a value built for it instead (`Done::with_value`, [tools](tools.md#results)),
never journaled and never sent to a model. Every action has one, so a script
reads fields rather than parsing lines written for a model. Keys are
snake_case, like the arguments; the script SDK's `browser` presents them in
camelCase ([scripting](scripting.md#the-browser)).

A tab-scoped action's value says where the tab is afterwards and what happened
on the way:

- `url`, `title`: the tab's location after the action, `null` when the page
  would not say.
- `readiness`, when a readiness observation ran: `{state, timed_out,
  elapsed_ms}`, `state` one of `ready`, `empty`, `loading` and
  `redirecting`. With a `wait_for` condition it adds `matched`, whether the
  last observation matched it, and `changing: true` when the condition was
  accepted on a page that never went quiet. The model's `readiness:` line says
  the same.
- `note`: what launching or maintaining the browser had to say, and for
  `eval` what was cut.
- `opened_tabs`: the URLs of tabs the action opened; `closed_tabs`: how many
  closed; `tab_closed: true` when the tab being driven was one of them.
- `elements`, for an action that changes the page: its actionable elements
  afterwards, as `read_page` lines (`button "Save" [ref_ab_12]`). It is the
  bounded list the model is sent when the list changed, but code gets it
  every time, since code keeps no copy of the last one. `more_elements` counts
  those left out, which `read_page` lists.
- `screenshot`, when one was taken: `{path, width, height}`; `{path,
  unchanged: true}` when it was pixel for pixel the last one, whose path it is;
  `{error}` when taking it failed after the action succeeded.

Then per action:

- Actions that do something (`navigate`, `back`, `forward`, `reload`,
  `click`, `move`, `drag`, `type`, `key`, `scroll`, `scroll_to`,
  `form_input`, `form_fill`, `tab`, `set_viewport`, `screenshot`) add
  `result`: the line saying what happened (`clicked button "Save"
  [ref_ab_12]`), which is the model's first line.
- `eval` adds `value`, `type` and `truncated`, as described above.
- `text` adds `text` and `truncated`: the whole page text, cross-origin
  frames included and no-break spaces made plain as for the model, up to
  512 KiB as a JSON string (including quotes and escapes), rather than the
  model's 8,000 bytes, and cut on a character boundary past that. The SDK
  returns the text prefix; the raw tool result exposes `truncated`.
- For `eval` and `text`, if surrounding metadata would make the reply too
  large for the script host, optional metadata is omitted and `url` and
  `title` are `null`; the payload, its truncation diagnostic and any readiness
  outcome are kept.
- `read_page` adds `elements` (every listed line), `truncated`,
  `next_cursor` (`null` on the last page) and, when cross-origin frames could
  not be listed, `blocked_frames`.
- `console` adds `entries`, one string per entry.
- `tabs` is `{tabs: [{index, url, current}]}`, `current` marking the last
  targeted tab. It has no location: it is session-wide.
- `new_tab` is `{index, url, title, result}`: the tab it opened, which no
  later result announces as new.
- `close` is `{closed}`, whether a browser was open.

`Async::Never`, because the result is the point: a click whose screenshot
arrives later is a click the model cannot check. `Concurrency::Exclusive`
orders direct calls within one agent, since they operate on the same browser.
Different agents own different browsers; this ordering policy is not a lock
for concurrently scripted calls within one agent.

---

## The process

**implemented.** `firefox --profile <dir> --no-remote --new-instance
--remote-debugging-port 0 about:blank`, plus `--headless` by default, and
system access for a streaming one. The first
browser tool call may set its `headless` parameter to `true` or `false`; that
choice lasts until `close`. A call that asks an already-running browser to change
mode is refused with an instruction to close it first rather than silently
restarting it and losing its tabs. Setting `BRUH_BROWSER_HEADLESS=0` changes the
default for calls that omit the parameter.

- **Port 0.** Firefox picks a free port and prints
  `WebDriver BiDi listening on ws://…` to stderr, which is the only way to learn
  it. Two bruh sessions can therefore run at once.
- **System access, only when streaming.** Granted by
  `MOZ_REMOTE_ALLOW_SYSTEM_ACCESS=1` in Firefox's environment (Firefox 159 and
  later). The old `--remote-allow-system-access` flag is not passed: 159 ignores
  it as a grant, and launched with it refuses BiDi its initial tab as
  privileged. An older Firefox, which read only the flag, therefore streams
  frames rather than native video. A browser that does not stream has the
  variable removed from what it inherits. A browser in a streaming viewer
  catalog ([live viewing](#live-viewing-human-takeover-and-repro-recording))
  — every browser a web conversation registers, watched at the moment or
  not — needs it
  to open a privileged `mediaSource: "browser"` video track and an
  `RTCPeerConnection` in Firefox's chrome context, without touching any page's
  permissions. Chrome scripting is everything the user can do, so a browser
  nobody can watch, and one in a frames-only catalog (the terminal's, see
  [in the terminal](#in-the-terminal)), is launched without it. No network
  preference changes with it: Firefox offers that privileged peer's real host
  addresses (not mDNS names a viewer elsewhere could not resolve), while pages
  keep their host addresses obfuscated as usual. A watchable browser does keep
  no back-forward cache (`browser.sessionhistory.max_total_viewers` 0): Firefox
  announces no load for a page restored from it, and that page's recorder falls
  silent. Back and forward, the agent's included, load pages afresh there.
- **`--no-remote --new-instance`.** Never join, and never become, the Firefox the
  user is already running. A remote instance would ignore our profile and our
  port, and the model would be driving their browser.
- **stderr is drained for the whole run**, not until the URL appears. A pipe
  nobody reads fills up and blocks the browser. The last 25 lines are kept for
  the error message when it does not come up, and a failed launch waits for that
  reader before reporting: the reason is in what the process printed, and on the
  paths where it has already exited that output is still in flight.
- **The failure message does not depend on a race.** A dying process closes its
  stderr and exits at the same moment, so "closed its output" and "exited with
  3" are both true and either could win. The exit status is asked for after the
  fact instead, so the message is the same every time — a diagnostic that varies
  by scheduling is a diagnostic nobody can act on.
- **A private clone on every launch**, beside the base, named
  `<base>-session-<unix-seconds>-<bruh-pid>-<random>`. The timestamp records creation
  time without relying on directory mtime, which Firefox changes. Random allocation
  avoids collisions even between browser tools in one process, or close/reopen
  cycles. The first result
  explains that changes are discarded on close. Copying happens on a blocking
  worker, not on the async executor. Failed or cancelled launches discard their
  clones too; normal close/drop kills Firefox and removes its clone.
  Locks, pid files, compatibility state, caches and extensions are not cloned.
  A base `user.js` is preserved; otherwise the clone gets bruh's defaults.
  The page-focus requirement above is appended in the clone in either case.
- **Headful rendering does not depend on the user's workspace.** On Linux,
  headful launch also appends `widget.wayland.vsync.enabled = false` to the
  private clone. Firefox then uses a software clock instead of waiting for
  Wayland frame callbacks, which stop when the compositor hides a window.
  Without this, an idle hidden window can stop delivering animation frames and
  `ResizeObserver` notifications: a dashboard renders its headings but never
  sizes its panels, and a screenshot quietly photographs that incomplete state.
  The tool must not switch desktop workspaces to make a page render. Keeping
  frame work alive in the hidden automation browser is intentional; headless
  launches and the user's base profile are unchanged.
- **Headless screen and pointer parity.** Headless launches set
  `MOZ_HEADLESS_WIDTH` and `MOZ_HEADLESS_HEIGHT` larger than the window (at
  least `1920x1080`, expanding to `2560x1440` or `viewport + chrome` when a
  larger viewport is configured) so `screen` is always larger than `outer`, and
  set `ui.primaryPointerCapabilities = 6` and `ui.allPointerCapabilities = 6`
  (`Fine | Hover`) in the clone's `user.js` so `matchMedia('(hover:hover)')`
  and `'(pointer:fine)'` match desktop Firefox rather than reporting false.
- **Startup defaults preserve customization.** Welcome tabs, update prompts,
  session restore and external-protocol defaults are supplied only when the
  base has no `user.js`. Only the required page-focus, headless pointer,
  headful Linux rendering and (for a watchable browser) back-forward cache
  preferences override copied settings; preparing the same clone again does not
  duplicate those overrides.
- **No WebDriver recommended preferences.** Firefox's remote agent otherwise
  installs its WebDriver "recommended preferences" as defaults, and pages can
  observe several of them: `window.open` succeeds without a click, geolocation
  and permissions use test providers, tracking protection is off and screen
  orientation locks. The clone sets `remote.prefs.recommended = false` and
  keeps only entries no page can see: no first-run, terms or crash-restore
  pages, no prompts that wait for a human, immediate input delivery, file
  input by path, no tab unloading, no saved or filled passwords and forms, no
  translations, updates or telemetry, Firefox Sync kept away from the copied
  account, and file pages that may load their neighbours. The clone also keeps
  `focusmanager.testmode`: a compositor never focuses a window on a hidden
  workspace, a headless window has no window manager at all, and BiDi
  activation would wait for that focus forever; a page that asks
  `document.hasFocus()` sees the window as focused, as the watching human
  does.
- **A pid file** in the private profile directory, as RFC 0003 asks. On browser
  launch, abandoned clones are swept only when their
  owning bruh pid is dead. A leftover Firefox is killed only when `/proc` confirms
  the recorded pid is a Firefox with this exact `--profile` argument. Live owners, symlinks and
  unrecognized live browsers are left alone. Without process-identity support,
  uncertain leftovers are retained rather than killed on a guess.

---

## Browser compatibility

**A persistent profile.** Challenge sites build trust over sessions: the
person's own browser passes Cloudflare because it is the same browser as
yesterday. Every launch otherwise clones the configured profile into a
throwaway copy removed on close, so a fresh clone starts cold every time.
`persistent: true` on the first browser action switches the browser to one
dedicated profile instead: seeded once from the configured base, then never
copied or removed. Cookies, site data and history accumulate across
sessions, like the browser a person uses. The profile sits beside the base
as `persistent-session`, is locked exclusively while in use, is never
swept, and `close` leaves it in place.

**A natively clean Firefox.** Firefox can start its remote agent at runtime as
"not browser automation" (`RemoteAgent.startAtRuntime({ isBrowserAutomation: false })`,
the API its own remote-control feature uses): `navigator.webdriver` is then
false with no injected script, masked getter or replaced function. bruh uses
this whenever the launch binary carries its autoconfig
(`defaults/pref/autoconfig.js` and `firefox.cfg` beside the binary; see
`crates/browser/stealth/`): the launch drops `--remote-debugging-port`,
marks the launch with `BRUH_DYNAMIC_AGENT`, lets Firefox allocate the port
(`BRUH_AGENT_PORT=0`, via a one-hook omni.ja patch), reads the listening
URL from stderr as usual, and skips the compatibility preload. The masking
below remains the fallback for a Firefox without the autoconfig.

The Firefox remote-debugging flag sets `navigator.webdriver` to `true`, even
when bruh drives a visible browser on the owner's behalf. Some public sites
reject that signal before displaying a registration form. Changing only the
user-agent does not address it: in a fresh-profile A/B/A check against JR-EAST,
the native Firefox signal gave HTTP 403, reporting `false` gave HTTP 200, and
the native signal gave 403 again.

**implemented.** The BiDi handshake installs a main-world preload script before
any navigation. It changes only the existing `Navigator.prototype.webdriver`
getter to return `false`, retaining its property flags and leaving the navigator
instance without an own `webdriver` property. The preload is not scoped to a
context or sandbox: it runs before page scripts in subsequent documents,
frames (including cross-origin ones), and new tabs. It is also applied to the
initial about:blank realm, which exists before a preload can run. A rejected
preload registration fails startup with a diagnostic rather than silently
leaving different pages with different behavior.

No user-agent, engine version, platform, language, TLS settings or other browser
capabilities are fabricated. The base and personal profiles are unchanged.
Firefox 159 has no preference that reports `navigator.webdriver = false` while
the remote agent runs from `--remote-debugging-port` (`dom.webdriver.enabled`
is absent and `RemoteAgent:IsBrowserAutomationRunning` is unconditional for CLI
sessions). Because a bare `Proxy` causes SpiderMonkey's native
`Function.prototype.toString` to return `"function () {\n    [native code]\n}"`
instead of `"function webdriver() {\n    [native code]\n}"` and adds a `Proxy`
`apply` stack frame on illegal-receiver `TypeError`s, the earlier "do not
replace `Function.prototype.toString`" rule was updated: the preload proxies
`Navigator.prototype.webdriver`'s getter (retaining its name, length, property
flags, `Reflect.ownKeys`, prototype chain, and receiver `TypeError` message),
strips its own `apply` wrapper frame from `Error.stack` on thrown receiver
errors, and installs a `WeakMap`-backed `Function.prototype.toString` proxy
that returns the native string for the masked `webdriver` getter and for
`toString` itself (preserving `.name`, `.length`, descriptor flags, `Reflect.ownKeys`,
and absent `toSource`, and checking reachable same-origin windows when a masked
getter or `toString` is inspected cross-realm). Worker navigators
are left native: `webdriver` is a Window/Navigator API, not a WorkerNavigator API;
no synthetic worker property or Worker-constructor wrapper is installed.
**Console recording.** While a session subscribes to `log.entryAdded`,
Firefox serializes every value a page passes to `console.*` with its X-ray
wrappers waived, so the page's own getters and `toString` run. Devtools-open
probes log exactly such values and count the reads. **implemented.** The
session subscribes only on the model's first `console` check. Until then,
neither the `console` action nor the live view sees console output or
uncaught exceptions; failed requests still arrive through network events.

This removes measured compatibility obstacles, not all ways of recognizing
a driven browser. It does not solve CAPTCHAs or override site permissions, and a
payment-risk error alone does not identify which browser signal caused it.
Tests use local pages only and record the value in the first page script, not
merely in an evaluation after the document has loaded. Worker and cross-origin
frame probes also check that unrelated native APIs and identities are unchanged.

---

## Sign-in rejection diagnostics

**implemented.** When Google redirects the current tab to its HTTPS
`accounts.google.com` sign-in rejection page and that page says "This browser
or app may not be secure", the result includes a sign-in diagnostic. This is a
site-side refusal, not a failed browser command or proof of a bad password.
Google documents software-controlled browsers among several possible causes;
the diagnostic must not claim to know which signal triggered the refusal.
Headful mode still uses WebDriver BiDi and does not guarantee sign-in support.

The result keeps the page, screenshot and refs usable and suggests signing in
in ordinary Firefox, selecting that profile once with `:browser-profile`, then
closing/reopening the tool for a fresh snapshot. Selection authorizes future
copies of the source's current cookies, saved logins, localStorage and IndexedDB across
sites, not just Google. Already-open browsers are unchanged. This is a local
terminal workflow, not a transfer of credentials to a remote computer or a
command available in every frontend. An authenticated snapshot is not a
guarantee of site acceptance; supported OAuth/API integrations are the alternative.

The diagnostic itself does not retry credentials, change browser identity,
import credentials, close tabs or start another browser. A similar message on
another origin, another Google page, or a different rejection message does not
trigger this specific diagnostic. Tests use local fixtures, never live accounts.

---

## The WebSocket

**implemented.** Hand-written, in `ws.rs`, in the subset this needs: localhost,
plaintext, one peer we spawned ourselves, no extensions, no subprotocol.
Fragmentation and 64-bit lengths are handled because a screenshot is large
enough for the peer to split it.

A message over 64 MB is **skipped, not fatal**. It is read through in chunks
and dropped; only its first kilobyte is kept, enough to tell what it was. A
skipped reply fails the command that asked for it, naming its size, rather than
leaving it to time out as if the browser had hung. A skipped event becomes a
console line. Nothing the tool asks for comes near the limit, but a page can:
an airline's seat map logged 360 MB in one console call, and refusing that
frame used to end the session — and with it, through `Proc::drop`, the
browser. A header claiming more than 4 GiB is still refused: that is a
desynced stream, not a large message.

Two things are deliberately not done, and are safe only because of where this
connects: `Sec-WebSocket-Accept` is not verified — the digest distinguishes a
real endpoint from a confused proxy, and there is no proxy on a loopback socket
to our own child — and masking is not cryptographically random, since masking
exists to protect intermediaries and there are none.

---

## Configuration

Flags on the `bruh` command line win over all of these: `--browser`,
`--browser-profile`, `--browser-viewport`, `--browser-headless`, and
`--no-browser`. A flag is this run; an environment variable is every run. The
browser tool's `headless` parameter wins over both when it starts a browser. A
`--browser` that names a binary which is not there is an error at startup rather
than a silently missing tool — someone who asked for `firefox-nightly` and got
no browser tool would have to guess why.

| variable | effect |
|---|---|
| `BRUH_FIREFOX` | which binary. Otherwise the first of `firefox`, `firefox-nightly`, `firefox-esr`, `firefox-developer-edition` on `PATH`. |
| `BRUH_FIREFOX_PROFILE` | base profile to clone. Default `~/.bruh/browser/firefox/default`. |
| `BRUH_BROWSER_HEADLESS` | `1` or `0`. Default: `1`; set `0` to show the browser window. |
| `BRUH_BROWSER_VIEWPORT` | `1280x800`. Changes the coordinate space and the advertised description with it. |

Every one of those has a builder method — `with_profile`, `with_viewport`,
`with_shots_in`, `with_headless` — because configuration reachable only through
the environment is configuration a test cannot set without racing every other
test in the process.

The tool is registered only when a Firefox is found. A tool the model can call
and never succeed with costs it a round trip to discover that — the same bargain
`bash` makes with `sudo`.

---

## Testing

**implemented.** Three layers, none of which needs Firefox, and one that does.

**Units, over pure functions.** Every `input.performActions` payload is built by
a function with no session in it and asserted directly: that a click moves
before it presses, that a drag travels with a duration, that no chord leaves a
key held. Same for the `Plan`: every required argument, every default, every
limit. The frame codec is tested against RFC 6455 as written in the test rather
than against the writer in `ws.rs` — masking, both extended length forms,
fragmentation, control frames, a close, a truncated header, an absurd length
that must be refused rather than allocated.

**The actor, over channels.** A scripted peer with no socket: handshake, an
unsolicited event arriving while nothing executes, a command error that does not
end the session, a late answer that must not be misdelivered to the next caller,
and a peer that hangs up on callers who must be told rather than left waiting.
That is RFC 0003's proof of concept.

**The whole stack, over loopback** (`tests/driven.rs`). A `TcpListener` speaking
the server side of RFC 6455 and BiDi, plus a shell script standing in for
Firefox — it announces a port on stderr the way Firefox does, then sleeps. That
covers process launch, port discovery, the frame codec, the actor and the tool
together: that the handshake happens in order, that one browser serves every
call, that four calls arriving at once start one browser, that a hung-up browser
is replaced on the next call, that closing kills the process group and dropping
the tool does too, that a fragmented reply is reassembled, that a refused
command is data and the session survives it. Concurrent tools clone the same
starting credentials, a base refresh leaves open browsers unchanged, reopening
picks up the refresh, and cancelled launches remove their private profiles.
Snapshot units also exercise separate owner processes, concurrent imports and
readers, private permissions, and conservative abandoned-clone cleanup.

Loopback is not "the network" in the sense `AGENTS.md` forbids: there is no
server but the one three lines above the assertion, and no fixture can record a
click.

**Firefox itself** (`tests/firefox.rs`), `#[ignore]`d, because the suite has to
pass with no browser installed and nothing in `cargo test` may depend on a 300MB
program starting. It drives a page on disk and asserts the things this document
*claims* rather than the things this crate controls: that the viewport really is
1280x800 at a ratio of 1 in `window.innerWidth`, that a screenshot changes when
the page does, that typing after a click in a *previous call* reaches the
element that call focused, that a right click raises `contextmenu`, that
non-ASCII and non-BMP text types correctly, that an uncaught exception reaches
the console. Two real Firefox instances also start concurrently from one base,
inherit its preferences without modifying it, and pick up a refresh only on
reopen. Rendering fixtures check native animation frames and `ResizeObserver`
notifications after an idle interval in headless mode and, in a separate
Linux/Sway-only test, with the tool's own headful window moved to a hidden test
workspace. The latter asserts that the browser stays on that hidden workspace
without desktop focus during browser actions; it never moves another
application's window or prevents the user from switching among their own.

```
cargo test -p bruh-browser -- --ignored --nocapture
```

**And a benchmark**, because tests written next to the code test what its author
thought of. [`bench/browser`](../../bench/browser/README.md) is ten tasks on
local pages that score themselves — click one of four plausible buttons, fill a
login, answer a `confirm()`, read a code out of a tab a link opened, count red
squares in a screenshot. The page reports its own verdict to the runner, so an
agent that says it finished without finishing scores zero.

It found the `contextCreated`-replay bug on its first run, which is the argument
for having it.

`tests/scraping.rs` replays a scraping session's failures against loopback
pages: a search that replaces itself right after load and documents whose root
or body briefly leaves (readiness must not fail), listview rows that point back
at their list (cycles), data that arrives in a page global, late or in chunks
(`wait_for: {js}`), an article under a consent dialog, an ad component's
shadow root and page furniture (`text` precision and recall), and two scripts
scraping different pages through one browser (wrong-page reads). Its
`scraping_report` prints every measurement as JSON, so the same scenarios can
be run against an older build.

`tests/native_selection.rs` is a local fake-checkout regression, not a payment
attempt. Three distinct loopback origins exercise nested cross-origin inputs;
a same-origin variant verifies that focus routing is not specific to unreadable
frames. Plain inputs and contenteditable editors exercise native selection and
caret placement. Only synthetic values are used. The tests cover Ctrl+A/Backspace,
selection replacement, insertion at a clicked caret and refusal after focus is
lost. Run them with `cargo test -p bruh-browser --test native_selection -- --ignored`;
`BRUH_TEST_HEADFUL=1` uses a visible disposable Firefox profile for the same tests.

The live viewer is tested in four layers. The pure parts of `live` (merging
steps, page reports, the block's round trip and bound, key and input batching,
the catalog) are unit tests in `src/live/tests.rs`. Its scripts run under
QuickJS against stand-ins in the normal suite: `tests/wheel_js.rs` (scroll
boundaries, cancellation and containment), `tests/webrtc_js.rs`
(captures stopped on every failure, stop and switch path) and
`tests/recorder_js.rs` (which fields are secret, and that a password revealed
before it is focused, added later, or inside a shadow root stays one). `tests/live.rs` runs the
rest against `testing::FakeFirefox` (feature `test-support`, also used by the
web crate's tests): a scripted BiDi server and a stand-in binary that records
its launch arguments, so the system-access flag, the recorder's installation,
refusal through the tool, takeover and recording around a held agent action,
streams, release, private mode, input dispatch (into frames from other
sites too, including a frame scrolled partly out of view), windows a page
opens, marks and catalog notifications are all checked in the normal suite.
What only Firefox can show is
`tests/live_firefox.rs`, with a second Firefox as the viewer: an offer answered
from a page, the video's pixels checked against the page's colour, a stream
switched to a new tab and back to the background one, whose pixels must keep
changing, JPEG frames and their etags, takeover refusing the agent, human input
landing, clicking, typing and scrolling in a tall cross-site form after the
tab has scrolled, a click and typing reaching a frame from another site and the window
its button opens shown and, once closed, left again, the recorder's own reports (a password typed, revealed and typed again
never recorded, nor a password revealed before its first focus or added
later), back and forward saying where they arrived with the page they
returned to still heard, a click saying whether it left somewhere to type (a
text input, an editor and a field in a frame yes; a button and a checkbox
no), a site served over loopback whose traffic is told as a person would
tell it (no abandoned requests or beacons, one arrival for a redirect, Back
arriving on commit while an image holds `load` back, no click for Enter in a
form), and the steps handed over once. `tests/live_quality.rs` measures the
video against the page's own screenshot: AV1 negotiated, and at least 40 dB
(clean text) at rest, half a second after a jump and after scrolling, with
bitrate, quantizer and CPU printed. A watchable browser
keeps no back-forward cache: Firefox announces no load for a page restored
from it, and that page's recorder falls silent.


## Browser state layout

Owned profiles are grouped beneath `~/.bruh/browser/firefox/`: `default` is the
base, `default-session-<unix-seconds>-<pid>-<random>` an ephemeral clone.

**Garbage collection.** Normal close removes a clone immediately. On first use,
the browser sweeps abandoned clones of the default base; launch also sweeps the
selected base's clones, including explicit overrides. Unused browser tools do
not start maintenance tasks or scan profiles.
The previous `<base>-session-<pid>-<random>` names are still recognized. A dead
owner is enough to reclaim these disposable clones; the timestamp is useful for
inspection, not permission to delete a live session. Future or malformed timestamps
are left alone.

Older `<base>-<pid>` fallback profiles are collected after **seven days** without
a directory modification, and only with a dead owner and no uncertain live
browser. This gives the old persistent fallbacks a grace period instead of
silently discarding recent logins during the upgrade. Age never overrides the
process/lock checks. Base profiles, symlinks, unknown names, import/backup
directories and profiles promoted to bases (identified by their sibling
`.bruh-lock` file) are retained. GC is best-effort and never prevents a launch.

On first browser use, legacy `~/.bruh/firefox` and numeric
`~/.bruh/firefox-<pid>` directories are moved there
without copying or deleting their contents. Live/unknown locks, live owning
processes, symlinks and destination conflicts are left untouched and reported.
A shared legacy profile still in use remains discoverable until a later launch
can move it; new clones nevertheless use the new namespace. Explicit
profile overrides opt out of automatic relocation. Renames use the platform's
atomic no-replace operation (Linux/macOS); unsupported platforms retain the legacy
profiles. Migration failures are reported in the browser result without preventing
launch.
Existing screenshots stay at
`~/.bruh/screenshots/` so paths in old session records remain valid.

---

## Live viewing, human takeover, and repro recording

**implemented.** (`crates/browser/src/live.rs`,
[RFC 0026](../rfcs/0026-browser-live-view.md)). A frontend that can show the
browser to a human attaches a `BrowserCatalog` to the root `Browser` and
registers it under the root's name before its registry is shared.
`fork_for_agent` registers each child's fork under the child's name, so every
agent's browser is listed, in creation order, before any Firefox starts. Forks
happen before an agent is admitted, so two concurrent creates of one name both
register; a name stands for its newest live browser, which is the installed
agent's once the loser drops its fork. The catalog holds browsers weakly:
deleting an agent drops its browser and its Firefox, viewers or not. Process isolation and lazy startup are unchanged. The
seam knows no HTTP and no page; `bruh web` is one frontend, and an MCP server
could expose the same `LiveBrowser` methods.

**Status.** Running or not, headless, the viewport, the tabs with their URL and
title, the agent's active tab, who holds control, private mode, steps recorded
and not yet handed over, and whether native streaming is possible. A status
never launches Firefox and never waits out a launch in progress. The catalog's
revision changes whenever any of that may have: a launch, a close or a crash, a
tab opened or closed, a load, a switch of the active tab, control, recording.

**Watching never touches the model's state.** Neither streams nor frames launch
Firefox, write to `~/.bruh/screenshots/`, or change `last_shot` or
`last_elements`. Only a mark, which a human asks for, writes a keyframe there.
A frame that cannot be taken because Firefox is not running is a different
error from a capture that failed, so a frontend can offer to start one rather
than report a fault.

- **Native WebRTC.** In the chrome context (`browsingContext.getTree` with
  `"moz:scope": "chrome"`) a small manager captures a tab by its `browserId` with
  `getUserMedia({ video: { mediaSource: "browser", … } })` — Firefox's own tab
  sharing, rendered frames in headless and headful alike, background tabs
  included — and sends it from Firefox's own `RTCPeerConnection`. `start_stream`
  returns a complete, non-trickle offer (`iceServers: []`, host candidates);
  `answer_stream` applies the viewer's answer; `switch_stream` swaps the tab
  with `RTCRtpSender.replaceTrack`, without renegotiating. The track is hinted
  as `detail`, so under pressure Firefox keeps resolution and lets frame rate
  give way; its send settings are given as it is added (set later, Firefox
  refuses them). Congestion control picks the bitrate from what the viewer
  reports getting, up to WebRTC's ceiling for the resolution (~5 Mbit/s at
  1280x800, which no preference raises). The viewer is offered AV1, then VP8,
  then VP9, and nothing else (`offer_codecs`): measured scrolling a page of
  text and pictures, AV1 stays clean at ~1.5–2.5 Mbit/s and is sharp again
  within a quarter second of a jump, where VP8 turns blocky at its ceiling
  and takes a second; at rest VP8 is a little sharper (about 1.5 dB), AV1
  already being at its finest quantizer. AV1 costs about 40% more CPU while
  the page moves. A viewer without AV1 picks VP8. H.264 is never offered:
  Firefox encodes it only with an OpenH264 plugin a fresh profile lacks. The
  order is set on the offer the viewer gets, not with Firefox's
  `setCodecPreferences`, which leaves feedback lines for removed codecs that
  Chrome refuses. Firefox offers a candidate for every
  interface, container bridges included; `offer_preferring(offer, address)`
  ranks its UDP candidates on one address above the rest, so a viewer that can
  reach only that address (a phone over Tailscale) tries it first instead of
  last. Only the viewer's order changes. A peer that is never answered within 30
  seconds, fails, or stays disconnected for 15 stops its capture; a browser
  keeps at most four streams, the oldest giving way.
- **JPEG frames.** `frame(tab, quality, since)` is one
  `browsingContext.captureScreenshot` as JPEG, with an etag of its pixels; asked
  again with that etag, an unchanged page is no frame at all. A viewer asks for
  the next frame once it has drawn this one, so frames never queue.

**Takeover.** `take_control` marks the browser human-controlled first, so no
agent action can start, then waits up to five seconds for one in flight, then
starts Firefox if it is not running. Under human control every agent `browser`
call — `close` included, which would shut Firefox under the human's hands — is
refused before anything starts, with a model-readable error saying the user has
the browser and the model must wait rather than retry. Refusal is the right
answer rather than waiting: a call that waited would hold the turn, and with it
the very message the human is about to send. `release_control` releases held
input (`input.releaseActions`), clears the screenshot and element caches so the
agent's next call sees the page afresh, ends private mode and hands back.
Control does not lapse when a viewer disconnects: the browser stays paused until
someone returns it, never silently back in the agent's hands.

**Human input** is refused unless the human holds control, and runs under the
tool's operation lock. Consecutive pointer, wheel or key events go as one
`input.performActions`, in order, on the same `mouse`, `wheel` and `keyboard`
sources the tool uses, so hover and held keys are the page's state rather than
one driver's. Coordinates are CSS pixels in the viewport status gives, moved
onto the page as it is and clamped into it. The two can differ under the
viewer: Firefox takes room from the page for a bar of its own (a payment page
shrank from 800 to 743 pixels), and a window a page opened can resize itself.
The viewer is shown the page as it is (video and frames have its own size) and
scales the point the human chose in that picture into the viewport it was
told; sent unmapped, a click on a field lands lower down, on the help text
under it. So each tab's own viewport is measured once per batch of pointer or
wheel input, and points and wheel distances scaled from the one to the other;
a page that cannot be asked is taken to be the size told. Keys are
DOM `KeyboardEvent.key` values mapped onto WebDriver's; dead keys, IME process
keys and lock keys are dropped. Forwarded text uses the same key mapping as the
tool without the agent's pacing, a newline being Enter. Input goes where a
person's would: Firefox delivers input to the document of the browsing context
it is sent to, so sent to the tab, a click
over a frame from another site (a payment provider's button, a sign-in) lands
on the `<iframe>` element and never reaches the page inside. Pointer and wheel
events are followed into the cross-origin frame under the point, as the tool's
own clicks are, and sent there in the frame's coordinates. Clamp the viewer's
point to the tab **before** that translation, never after: a visible point in
a partially scrolled-off frame can be farther down or across than the entire
tab viewport. A wheel sent to a cross-site frame is dispatched separately:
Firefox does not always chain it to the containing page. Give the frame the
real event first. If it did not cancel the event and no scroller inside can
take it in that direction, scroll the nearest eligible ancestor outside the
frame. Respect CSS overscroll containment and never replay the wheel event.
Keys and text go to the frame that has focus after preceding clicks in the
same batch. A press holds the rest of its gesture, as a browser's does:
until its buttons are released, moves and the release go to
the context it began in, held inside that frame's measured viewport, so a
button pressed in a frame is released there. Only the tab is ever activated.
Navigation, history, tab selection, new tabs and closing tabs are
viewer commands too; a selected or new tab gets the session's viewport, and
becomes the active tab the agent sees. So does a window a page opens
(`originalOpener` set: `window.open`, a link to a new window) while the human
holds control, as a browser brings it forward: shown with the next status,
once, at the session's viewport. When the page closes it, the tab that opened
it (the tab, when a frame in it did) is shown again. While the agent drives,
a new window is only reported to it. After events that end a click, `input`
says whether focus is now in something to type into — a text field or an
editor, followed into open shadow roots and frames, not a date or time input
a phone shows a picker for — so a touch screen can raise its keyboard. What
cannot be told is no: no keyboard on a guess.

**Repro recording.** While a human holds control, steps are recorded from two
sources, and only then: the agent's own input is not a repro. An agent action
that outlasted the takeover's wait is still running, and what it does is the
agent's too; recording starts once it has finished.

- A preload script in its own sandbox, in every realm — tabs, frames,
  cross-origin frames — so input made directly in a headful window is heard as
  well as input forwarded by a viewer. It reports what a person would say:
  clicks, double and right clicks on the actionable element (role, accessible
  name, and a selector that finds it alone where the page allows: its id, a
  test id, name, label, link, title or placeholder, else a short path from
  the nearest ancestor with an id), or on what the page made clickable (the
  pointer cursor). A click on the page itself is what it is when that is
  short to say (`heading "History"`, `text "…"`), else where it was ("the page
  under heading …"), not everything a container holds; typing once it pauses (as the value the field then
  holds), choices, keys that mean something on their own (Enter, Escape, Tab,
  shortcuts), submissions, and where scrolling came to rest. Reports arrive as
  `script.message` events on a channel the page cannot reach.
- The browser itself: committed navigations (`navigationCommitted`, with
  `load` for a Firefox without it: a slow image can hold `load` back for
  seconds, or forever if the human leaves first), fragment and history
  navigations (folded into the step in that tab that caused them, so "went
  back" says where it arrived), dialogs it accepted, the viewer's own
  commands, and console errors and failed requests (at most 20 of those; not
  a request the browser abandoned because the page was left or reloaded, nor
  a beacon or ping, telemetry nobody waits for, nor Firefox turning away a
  cookie). For Firefox’s English “Cross-Origin Request Blocked” browser error,
  keep the reason and any reported HTTP status, not the long resource URL that
  can crowd both out of the summary. A blocked read is not itself an HTTP
  status. Other locales and ordinary page console messages use the usual
  clipping. What fails on another site than the tabs are on (a request there,
  an error naming or thrown from there) is counted by host in one step,
  told after what came before its latest failure, rather than a step each:
  a page's own API on another domain still shows by name, with the first
  thing each host said, and a tracker's dozen failures do not bury what the
  human did. A page the tab itself was going to is the human's way, whatever
  its site: "Could not load …" is a step of its own, which the allowance
  for diagnostics never drops (a frame's page is a neighbour's, and
  counted). Sites are compared
  as registrable domains, near enough without the public suffix list. A new
  address within a second of an
  arrival in that tab, with nothing between but what failed as it landed,
  is the same arrival (a redirect,
  or the page settling its address): it updates that step rather than adding
  one. A route change only the page saw is a
  navigation too, but a page's report never completes a step: the page
  reporting may be the one being left. While a step in that tab waits to
  arrive, a new address the page reports is not a step either; the browser's
  word that follows says where the step arrived, even after steps the human
  took on the new page before its load; and for a second after it arrived,
  the page's own word is not heard at all, as it may come from the page that
  was left. A navigation the browser refused
  says so (`failed`) and waits for nothing, and so does one Firefox fails
  after it began (`browsingContext.navigationFailed`, matched by the id
  `navigate` or `reload` returned, or Firefox's own page for an address it
  could not load, `about:neterror?e=…`, which is no step itself: the
  request's failure is told already). None waits more than 30 s.

A field typed into in bursts is one step (the same field: two fields described
alike are told apart by selector and frame), told where its last burst came;
scrolling is one step per resting place; a double click replaces its two
clicks, whatever failed between them; the click Enter makes on a
form's default button is not another step; a page that scrolls itself on
arrival in a tab is not the human scrolling it. Password, payment and
one-time-code fields report a length, never a value — including a password a
"show password" toggle turned into a text field (one in an open shadow root
when the recorder has seen that root: once its host is added, alone or inside
anything else, once an event passes through it, or, for a root attached
later, once the human presses something), and a field whose autocomplete, name or label says it holds a
password, a one-time, verification or security code, a PIN or a secret
answer (in any spelling: `newpassword`, `OTPCode` and `otp1` count, `compass`
and `spinner` do not; erring toward redaction, so does a field called just
`pass` or `secret`, a boarding pass's included); nothing else is redacted. `private_mode` drops everything until it ends, a mark's
screenshot included, and its end leaves a step saying how much was not
recorded. `mark(note)` records a step with a note and a PNG keyframe in the
screenshots directory, which the model can open; it is allowed whoever holds
control. At most 400 steps are kept, the middle going first. `discard` forgets
them.

**Handover.** `take_activity` takes every step not yet handed over, whether or
not the human still holds control, and the frontend appends it to the human's
next message to that agent — not to a command, an instruction to the harness
rather than a message (whatever it gives the model is its own text). The
steps are taken with no wait between taking and returning them, and where the
page is, asked first, is bounded: a hung page holds no message up, and a
caller that goes away loses nothing it did not hold. The block is JSON the
model can read exactly, then a line saying whether the human still holds
control, handed it back, or only marked moments while the agent drove (a
takeover handed back with nothing recorded hands nothing back, so a moment
marked later is only a mark), and is bounded to 48 KiB (again the middle going
first):

```text
<bruh-browser-activity>
{"agent":"root","url":…,"title":…,"viewport":"1280x800","steps":[{"t":1933,"kind":"click","summary":"Clicked button \"Apply coupon\"","target":"button \"Apply coupon\"","selector":"button#apply","x":488,"y":240},…],"total":4,"omitted":0}
</bruh-browser-activity>
They have handed it back: … Steps are oldest first, …
```

`split_activity` turns a prompt back into its text and a summary of the block
for display; text that only mentions the tag is left alone. Steps whose message
is refused are restored ahead of any recorded since.


### In the terminal

**implemented.** (`crates/tui/src/browser_view.rs`, `crates/tui/src/graphics.rs`,
[RFC 0034](../rfcs/0034-terminal-browser-view.md)). Ctrl-N or `:browser` opens
the shown agent's browser full screen in the alternate screen (the root's when
the shown agent has none). The tachyonfx renderer uses the same browser view
on its existing alternate screen; the transcript continues to receive updates
behind it. Closing it restores the conversation, including its draft and mouse
reporting setting. A change of conversation closes the view rather than
redirecting its keyboard or mouse input to the new conversation's browser.
The terminal reaches browsers through
`bruh_tui::BrowserView`, implemented over the host's RPCs, attached or on an
[embedded host](daemon.md#the-embedded-host) (default `bruh`;
[daemon](daemon.md#the-attached-terminal)). An embedded host's catalogs are
`BrowserCatalog::frames_only()`: browsers are watchable and recorded exactly
as `bruh web`'s, but launch without system access, because the terminal
never streams; `start_stream` is refused and `status.webrtc` is false. A
prompt or plain run registers none: it has nobody to watch. Attached, the browser is the daemon's, in its
streaming catalog, since the web UI may watch the same conversation; the
terminal asks only for frames, over `GetBrowserFrame`.

**Pictures.** The terminal requests quality 100 JPEGs by default. Repeated slow
frames (two taking at least 250 ms each, from request through terminal write)
step down to 92 then 85 and use coarser bins for adaptive palettes. Four fast
frames (at most 100 ms each) recover one step. Two unchanged polls restore
full quality, so a still page sharpens even on a slow link. Unchanged replies
are not timing samples. Frames are decoded and scaled
off the UI thread to the exact pixels they will fill, aspect kept, centred
between the headline (and a tab row when there are several) and the footer.
One frame is asked for at a time, and the next only once the last is drawn;
an unchanged page backs off to four looks a second, and input looks again at
once. The terminal is asked once what it can draw, with its input paused:
kitty's graphics query, DECRQM for SGR-Pixels mouse (1016), the cell size
(CSI 16 t), terminal version (XTVERSION), sixel register count (XTSMGRAPHICS),
and primary device attributes, whose reply ends the wait (at most
half a second). Kitty graphics wins (RGB, zlib, placed at a pixel offset,
replaced in place under one id, quiet so no reply arrives as input); sixel
comes next, with a height of whole six-pixel bands. On Foot reporting at least
1024 registers, each band gets its own palette of up to 1024 colours chosen
from its pixels, without ordered dithering. Foot retains earlier bands when
registers change. With the same placement and palette precision, Foot may
receive only the changed vertical span, rounded out to whole cells and bands.
Clearing or moving the picture invalidates this baseline. Other or unidentified
sixel terminals keep the fixed 6×6×6
cube with ordered dither plus 40 undithered greys. Anything else, or a terminal whose cell size
is unknown, gets half blocks (`▀`, two pixels a cell, through ratatui's own
diff). `BRUH_TERMINAL_GRAPHICS=kitty|sixel|blocks` overrides detection, for a
multiplexer that hides the terminal. A moved picture clears the screen first,
so no stale pixels remain beside the new one.

**Pointer.** The view enables mouse reporting (buttons, drags, motion, SGR)
while open, in pixels when the terminal reports SGR-Pixels, else at cell
centres. It restores the renderer's mouse reporting when closed. A point maps from the drawn picture to viewport CSS pixels. A press
on the picture while the agent drives takes control first and then lands; a
press that began on the page keeps reaching it, clamped, until released.
Moves coalesce to the latest. Watching, the wheel scrolls nothing and says how
to take control.

**Keys.** Watching, keys are the view's: `c`/Enter take control (or start
Firefox when it is not running, as `o` does), `m` marks a moment with a
note, `[`/`]` switch between agents' browsers, Esc/`q`/Ctrl-N close. In
control every key goes to the page as DOM key values, modifiers pressed around
it, except the browser's own: Ctrl-G hands back, Ctrl-L edits the address,
Alt-←/→ history, F5 or Ctrl-R reload, Ctrl-PgUp/PgDn tabs, Ctrl-T and Ctrl-W
open and close one (never the last), F2 private mode, F3 mark, Ctrl-N close.
Paste types its text.

**Closing hands the browser back.** A human who closed the view is not still
driving a page they cannot see, so the agent's next action is not refused for
nobody. The line under the status bar says how many steps go with the next
message. Sending a message (or telling a viewed agent) takes that agent's
activity and appends its block; a refused message restores it and keeps the
editor's text without it, and a colon command never takes it. Attached, the
daemon's `Send` does all of this itself, as for the web UI: the terminal
takes nothing, so the steps cannot be appended twice or lost between the two. The transcript
shows the message with a summary of the steps, not the JSON.

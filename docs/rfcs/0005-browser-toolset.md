# RFC 0005 — Anthropic's browser toolset, as the wire

**Status:** draft. Nothing here is built. Argue with it before it is.

Follows [`docs/specs/browser.md`](../specs/browser.md), which is shape **C** from
[RFC 0003](0003-long-lived-sessions.md) already built and shipping: one native
`browser` tool over WebDriver BiDi, with a JSON-Schema surface of our own
design.

This asks a different question. Anthropic ships a **browser toolset** whose
schemas the model was trained on, and OpenAI ships a **computer tool** in the
same spirit. Our tool is the same shape as both — viewport coordinates, a
screenshot per action, a session that outlives the call — so the question is not
*could we build this*, it is **whose schema should the model see**.

---

## The decision

**One implementation. Two advertisements. Refs first.**

| | |
|---|---|
| the tool | stays exactly one `Tool` impl over one BiDi session |
| on Anthropic | advertise `browser_toolset_20260801` and answer its 31 members |
| everywhere else | keep the portable `browser` tool, action enum and all |
| first | element refs, which are provider-neutral and the largest win here |

Two advertisements of one implementation, because the alternative — a tool per
provider — forks the part that took the work: the session, the drain, the
cleanup, the settle rules. The `Plan` enum in `crates/browser/src/lib.rs`
already exists as the internal normal form both surfaces resolve into; that it
was written for argument validation and turns out to be the right seam here is
luck, but it is the seam.

**Batching is a prerequisite, not a later phase.** Declare the toolset and the
model *will* emit several members in one turn — that is the contract, and the
reason both vendors moved to it. Core cannot express it today. So the native
path cannot ship before core can run an ordered batch that aborts.

---

## The API, exactly

Everything in this section is the wire as documented, not our reading of it.

### Declaration

```json
{
  "type": "browser_toolset_20260801",
  "configs": { "javascript_exec": { "enabled": true } },
  "cache_control": { "type": "ephemeral" },
  "allowed_callers": ["direct"]
}
```

No `name`. No `input_schema`. It is a client toolset: Anthropic injects the
member schemas server-side, we execute them. One browser toolset entry per
request, no duplicates. Supported on `claude-opus-5`, `claude-sonnet-5`,
`claude-opus-4-8`, `claude-fable-5`, `claude-mythos-5`; earlier models have only
the older `computer_20251124` behind a beta header.

### Dispatch

```json
{
  "type": "tool_use",
  "id": "toolu_01…",
  "name": "left_click",
  "toolset_name": "browser",
  "input": { "target": { "type": "ref", "ref": "ref_2" } }
}
```

**Route on `(toolset_name, name)`, never on `name` alone** — a custom tool may
share a member's name, and `screenshot` or `type` are exactly the names it would
share. Every result echoes `toolset_name: "browser"`.

### The 31 members

| group | members | inputs |
|---|---|---|
| navigation | `navigate` | `url`, `tab_id?` |
| | `screenshot` | `tab_id?` |
| | `zoom` | `region: [x0,y0,x1,y1]` viewport px, `tab_id?` |
| pointer | `left_click`, `right_click`, `middle_click`, `double_click`, `triple_click` | `target: Target`, `modifiers?`, `tab_id?` |
| | `hover` | `target: Target`, `tab_id?` |
| | `left_click_drag` | `from: CoordinateTarget`, `target: CoordinateTarget`, `tab_id?` |
| | `left_mouse_down`, `left_mouse_up`, `mouse_move` | `target: CoordinateTarget`, `tab_id?` |
| | `scroll` | `target: CoordinateTarget`, `scroll_direction`, `scroll_amount?`, `tab_id?` |
| | `scroll_to` | `target: RefTarget`, `tab_id?` |
| keyboard | `type` | `text`, `tab_id?` |
| | `key` | `text`, `repeat?` (1–100, default 1), `tab_id?` |
| | `hold_key` | `text`, `duration` (0–30s), `tab_id?` |
| timing | `wait` | `duration` (0–30s), `tab_id?` |
| reading | `read_page` | `filter?`, `depth?`, `ref?`, `tab_id?` |
| | `find` | `query` (natural language), `tab_id?` |
| | `get_page_text` | `tab_id?` |
| forms | `form_input` | `target: RefTarget`, `value` (string/number/boolean), `tab_id?` |
| | `file_upload` † | `target: RefTarget`, `paths?`, `document_ids?`, `tab_id?` |
| diagnostics | `read_console` †, `read_network` † | `tab_id?` |
| scripting | `javascript_exec` † | `text`, `tab_id?` |
| tabs | `new_tab`, `list_tabs` | none |
| | `switch_tab`, `close_tab` | `tab_id` (required) |

† disabled by default. The other 27 are on unless `configs` says otherwise.
`configs` takes `enabled` and `defer_loading` per member; every *enabled* member
must resolve to the same `defer_loading`.

### Targets

```
RefTarget        = { "type": "ref", "ref": "ref_2" }
CoordinateTarget = { "type": "coordinate", "x": 640, "y": 380 }
Target           = RefTarget | CoordinateTarget
```

Coordinates are viewport pixels, origin top-left — the same frame our tool
already pins at 1280x800 with `devicePixelRatio: 1`. Refs come from `read_page`
or `find`, are **scoped to a tab**, and **go stale after navigation**.

### `read_page` output

```
link "Documentation" [ref_1]
link "Getting started" [ref_2]
textbox "Search docs" [ref_3]
button "Search" [ref_4]
```

`filter`: `"interactive"` for interactive elements only, omitted for all
visible, `"all"` to include off-viewport. `depth`: integer ≥ 1, default 15.
`ref`: scope the read to one element's subtree. Output capped at **50,000
characters**; past that, return a truncation notice suggesting a narrower
`depth` or a `ref`.

### `key` vocabulary

DOM-style names, **not** X11 keysyms: `Enter` (not `Return`), `Backspace` (not
`BackSpace`), `Escape`, `Tab`, `Delete`, `ArrowUp`/`Down`/`Left`/`Right`,
`Home`, `End`, `PageUp`, `PageDown`, `F1`–`F12`, `Shift`, `Control`, `Alt`,
`Meta`, letters, digits, symbols. Chords join with `+` (`ctrl+a`,
`shift+ctrl+n`); **sequences are space-separated** (`Backspace Backspace`,
`ctrl+a Delete`).

`modifiers` on the click members is its own vocabulary: `shift`, `ctrl`, `alt`,
`meta`, joined with `+`.

`scroll_amount` is in wheel notches, 1–10, default 3.

### Results

Text, for most members — either an acknowledgement (`"Clicked element
ref_2."`) or the member's output (a `read_page` tree).

Images, for `screenshot` and `zoom`:

```json
{ "type": "tool_result", "tool_use_id": "toolu_01…", "toolset_name": "browser",
  "content": [{ "type": "image",
                "source": { "type": "base64", "media_type": "image/png", "data": "…" } }] }
```

A `browser_state` block, alone, for `new_tab` / `switch_tab` / `close_tab` /
`list_tabs`, and optionally attached to *any* other result to report a change:

```json
{ "type": "browser_state",
  "tabs": [{ "tab_id": "tab-1", "title": "Docs", "url": "https://…", "active": true }],
  "state_changes": [{ "type": "tab_opened", "tab_id": "tab-3" }] }
```

`state_changes` types: `tab_opened {tab_id}`, `download_started
{download_id,url}`, `download_completed {download_id,url,path?,size_bytes?}`,
`download_failed {download_id,url,error?}`.

Constraints that are easy to violate: exactly **one** tab has `active: true`;
max 100 tabs and 200 state_changes per block; omit the block or the field
entirely rather than sending an empty array; at most one block per
`tool_result`; **never** on an `is_error` result. Every string ≤ 4096 chars, no
control characters. `url` and `title` are **rendered verbatim to the model** —
sanitising them is ours to do, and they are attacker-controlled.

### Errors and batch semantics

```json
{ "type": "tool_result", "tool_use_id": "toolu_01…", "toolset_name": "browser",
  "is_error": true,
  "content": "Error: Navigation refused. Only http and https URLs are allowed." }
```

A turn may carry several members. The executor:

1. iterates them **in order**;
2. **stops at the first failure**;
3. answers every remaining call with `is_error: true` and exactly
   *"Not executed: an earlier action in this turn failed."*

### Tabs and images

`tab_id` is **client-assigned** — any stable non-empty string ≤ 4096 chars, and
never reused while an earlier result still lists that tab as open. We are the
source of truth for which tabs exist.

Screenshots must fit the model's image limits, and a **stricter per-image limit
applies once a request holds more than 20 images** (counting every screenshot
and zoom in earlier results). The API does not downscale — it rejects the
request with `invalid_request_error` before the model runs. An executor that
resizes must scale the model's coordinates back up by the inverse factor.

---

## What bruh does not have

Seven gaps, in the order they block things.

**1. `ToolSpec` cannot say "no schema".** It is `{name, description,
parameters}`, and a toolset has a `type`, optional `configs`, and no schema at
all. Needs a passthrough — a tool declaring "I am `browser_toolset_20260801`,
and here is the JSON-Schema version for providers that have never heard of it".

**2. `Item::ToolCall` has no `toolset_name`.** Routing on `name` alone is
documented as wrong. Both the call and the result need the field, and it has to
survive the session log and `--resume`.

**3. `Item::ToolResult` cannot carry a structured block.** It has `output:
String` and, since the browser work, `images: Vec<Image>`. `browser_state` is a
third shape. This is the same seam widened a second time, and the second time is
when a general answer stops being premature.

**4. No ordered batch with abort.** `Concurrency::Exclusive` gives a tool a
batch to itself, one call at a time, and `Parallel` runs them together. Neither
is "in order, stop at the first failure, mark the rest not-executed". This is
the hard dependency.

**5. No refs.** No DOM read, no ref table, no ref→element resolution, so
`read_page`, `find`, `scroll_to` and `form_input` have nothing to address.

**6. No per-call `tab_id`.** One current tab, addressed implicitly; the toolset
addresses tabs explicitly on every member.

**7. Held state is forbidden by construction.** `input::press` guarantees every
key it presses is released, and `click` always pairs down with up — deliberately,
because a stuck modifier poisons every later call. `left_mouse_down`,
`left_mouse_up` and `hold_key` require exactly the state that invariant
forbids.

---

## What already maps

Two thirds of it, because both designs made the same bet.

| member | today |
|---|---|
| `navigate`, `screenshot`, `hover`, `type`, `get_page_text`, `list_tabs`, `switch_tab` | `navigate`, `screenshot`, `move`, `type`, `text`, `tabs`, `tab` |
| `left_click` / `right_click` / `middle_click` | `click` + `button` |
| `double_click` / `triple_click` | `click` + `count` (capped at 3 — the cap is exactly right) |
| `left_click_drag` | `drag` |
| `mouse_move` | `move` |
| `scroll` | `scroll`, after notches → pixels |
| `key` | `key` — and `keys.rs` already accepts `Enter`, `ArrowUp`, `PageUp`, `Escape`, `Backspace` case-insensitively, so the vocabulary lands almost unchanged |
| `javascript_exec` | `eval` |
| `read_console` | `console` |
| `wait` | the `sleep` tool, or a new member |

Missing outright: `zoom`, `find`, `read_page`, `scroll_to`, `form_input`,
`file_upload`, `read_network`, `new_tab`, `close_tab`, `hold_key`, `repeat`,
`modifiers`, `left_mouse_down`/`up`.

---

## Refs, and why they come first

The toolset's one real capability advantage is that a click can name an element
rather than a pixel. `read_page` gives the model
`button "Search" [ref_4]`; the click carries `ref_4`; nothing depends on the
model measuring a screenshot.

That is worth having **on every provider**, which is why it is phase one and
why it is not gated on any of the seam work above. Proposed shape for the
portable tool:

- `read_page` action → the same rendering, `[ref_N]` and all, because a format
  the model has seen beats one we invented;
- refs assigned by walking the DOM in one `script.evaluate`, keyed per tab,
  invalidated on navigation;
- `click`/`hover`/`scroll_to`/`form_input` accept `ref` *or* `x`/`y`.

Resolution: keep a `ref → node` map in the page (a `WeakMap` and an id
attribute, or a numbered array held in a page global), then either compute the
centre and reuse the existing pointer path, or call
`element.dispatchEvent`/`.focus()` directly. **The pointer path is preferable**
— a real pointer event sequence at the element's centre is what a user does, and
what listeners on ancestors expect. Coordinates stay: when the DOM lies —
overlays, transforms, canvas — pixels are the fallback, which is exactly why
the toolset kept `CoordinateTarget` too.

---

## Decisions, with the reasons attached

**`find` is unresolved and must not be faked.** Natural-language element search
is a *client* responsibility here, and the honest implementations are a
heuristic (role + accessible-name match, ranked) or a model call. A heuristic
that quietly returns the wrong element is worse than not offering the member —
`configs` can disable it, and disabled beats wrong.

**The four optional members stay off unless asked.** `javascript_exec`,
`file_upload`, `read_console`, `read_network` are off by default upstream, and
that matches our posture: we already advertise `bash`'s `sudo` only when a
frontend supplied elevation. `read_console` is the one worth turning on early —
we already collect the entries.

**Sanitise `url` and `title`.** They are rendered verbatim to the model and
come from the page. A title is attacker-controlled text arriving inside a
trusted-looking block; stripping control characters is the documented minimum,
and length-capping is ours to enforce because the API's cap is a rejection, not
a truncation.

**Count images, don't resize.** The >20-image rule tightens limits mid-session,
and resizing forces inverse coordinate scaling — a second coordinate frame,
which is the bug class this whole design exists to avoid. Cheaper: keep
1280x800 PNGs, and when a session's image budget is nearly spent, stop
attaching screenshots to results that did not ask for one. We already have
`"screenshot": false` and a per-action default; this is that dial with a budget
behind it.

**Held state becomes allowed, and released on teardown.** `left_mouse_down`
without an `up` is a legitimate call in this API. The invariant changes from
"never hold anything" to "hold only what was asked, and release everything when
the session ends" — with `input.releaseActions` on teardown, which BiDi has for
exactly this.

---

## Rejected

**`oneOf` on the portable schema.** A discriminated union on `action` expresses
"these fields go together" — but it is advisory unless the provider does
constrained decoding, the strict-mode subset differs per provider (Anthropic
wants `additionalProperties: false` + `required`; OpenAI's strict mode takes
`anyOf` and not `oneOf`; Gemini's OpenAPI subset is patchier), and 17 variants
is 3–4× the flat schema's tokens on *every* request to *every* provider. The
flat schema plus `plan()` costs less and validates more.

And it is not fixing anything: **73 browser actions across the 16 benchmark
tasks, 0 refused** — the model did not send a single malformed combination, so a
schema that forbids them buys nothing at 3–4× the tokens. `bench/browser`
reports `refused` per task precisely so this stays a number. If it ever climbs,
the fix is the native toolset on Anthropic, not a hand-rolled union everywhere.

**A separate tool per provider.** Forks the session, the drain, the cleanup and
the settle rules — every part that was actually hard.

**Refs instead of coordinates.** The toolset kept `CoordinateTarget`, and it was
right to: overlays, transforms, canvases and shadow roots all defeat DOM
addressing, and a screenshot is the only thing that never disagrees with what is
on screen.

**OpenAI's `computer` tool, for now.** `{"type": "computer"}`, batched
`actions[]`, `computer_call_output` with a `computer_screenshot` — the same
exercise, no refs, and a third result shape. It is worth doing *after* the seam
work, because the seam work is what makes it small.

---

## Staged, with what each stage has to show

**1 — Refs, provider-neutral.** `read_page`, ref targets on the pointer
actions, `scroll_to`, `form_input`. Acceptance: a `bench/browser` task that
cannot be done by eye (an element whose visible label differs from its
accessible name), and a live-Firefox assertion that a ref survives a scroll and
goes stale on navigation.

**2 — Core seam.** `ToolSpec` passthrough, `toolset_name` on call and result, a
structured result block, and an ordered-batch-with-abort concurrency mode.
Acceptance: an ordered batch of three calls where the second fails, and the
third comes back with the exact halt sentence.

**3 — Native advertisement on Anthropic.** Declare the toolset, translate all
31 members onto `Plan`, `browser_state` on tab members. Acceptance: the same 16
benchmark tasks pass through the native path with the same model, and the
per-task action counts do not get worse. That is the number that decides whether
this was worth it, and the benchmark exists so it can be a number rather than
an argument.

**4 — The optional members.** `read_console` on, `find` only if a heuristic
survives its own benchmark task, the other two on request.

---

## Unresolved

- **`find`.** Heuristic or model call, and if a heuristic, what its failure looks
  like from the model's side.
- **Refs across frames.** `read_page` inside an iframe needs a per-frame realm;
  BiDi addresses frames as contexts, so the ref table is keyed by context, not
  tab. Our `tab_id` and the toolset's may not line up when frames are involved.
- **Downloads.** `state_changes` wants download lifecycle events; we track none.
  BiDi has `browsingContext.downloadWillBegin` — unexamined.
- **Whether `text` survives.** With `read_page` and `get_page_text` both
  present, our `text` action is one of them under another name.
- **The older `computer_20251124`.** Worth supporting for models that only have
  that, or worth refusing? Refusing is cheaper and the portable tool already
  covers those models.

# RFC 0003 — Long-lived sessions

**Status:** draft. Nothing here is built. Argue with it before it is.

Answers the browser-tool questionnaire, and answers it generally, because a
browser is not special.

[RFC 0002](0002-interceptors.md) left one thing explicitly open — *"Long-lived
handles. MCP servers, LSP servers, background tasks: roughly a million downloads
a month across pi's registry want to own a live thing, and nothing here expresses
it."* A Firefox controlled over WebDriver BiDi is that item with every hard part
switched on at once: a process to own, a full-duplex socket, unsolicited events
arriving while nothing is executing, session state across calls, megabyte
results, and cleanup after a trap.

So this is the RFC that item promised.

---

## The decision

**C now. B later, generalised. A rejected.**

Those are the questionnaire's own labels:

| | shape | verdict |
|---|---|---|
| **A** | guest-owned browser: the WASM plugin launches Firefox and holds the socket | **rejected**, and not narrowly |
| **B** | host-owned service, narrow capability, opaque ids | **the destination**, generalised past browsers |
| **C** | native tool wearing the plugin-shaped interface | **ships first**, and needs nothing new |

### A is rejected

Not because it is hard. Because the list of things it needs — start a process,
hold a raw socket, run while the loop is idle, keep handles across calls — is a
list of everything RFC 0002 removed, and removing them is what the sandbox *is*.
A grants a plugin the machine and then asks the capability table to describe what
it did. §What WASM binds cites `pi-fabric` approvingly for having no `process`,
no `require`, no fs and no net; A is the opposite of that, adopted to ship one
tool.

The questionnaire says a broad `exec` plus arbitrary sockets is not wanted merely
to make this tool possible. Agreed, and stronger: it would not make this tool
*safe*, it would make it *available*, and those differ by exactly the audit trail
this design exists to keep.

### C ships first, and it is not a compromise

`crates/core/src/tool.rs` already says it:

> *"Four built-in implementations live in `tools`; a plugin host will register
> more against this same trait, which is why the registry holds `Arc<dyn Tool>`
> rather than an enum."*

A native `browser` tool implements `Tool` — `name`, `description`,
`parameters` (JSON Schema), `async fn run`. A WASM tool, when the host exists,
is a `Tool` implementation that happens to call into a guest. **The agent loop
never learns the difference**, because the trait is the seam and `Registry` holds
`Arc<dyn Tool>`. That is the answer to §1.6 and it is already true.

So C costs no ABI, no capability, no weakening. It is the honest first step
rather than a holding pattern.

### B is the destination, and it is not about browsers

A browser, an MCP server over stdio and an LSP are one shape: **a host-owned
process with a bidirectional transport, addressed by an opaque id, outliving any
single call.** Building a `browser` capability would solve one third of it and
invite a `mcp` capability and an `lsp` capability behind it.

> The capability is **`session`**: open a host-managed session of a declared
> kind, exchange values with it, drain what it produced, close it. What the
> session *is* — a browser, a language server, a database connection — is the
> host's business and a grant's vocabulary.

The plugin gets ids and values. The host gets ownership and every hard problem
below.

---

## Why the host has to own it, in one paragraph

RFC 0002's restriction is *"a plugin cannot run when the loop is not running"*,
and BiDi events arrive when no export is executing. Something has to drain that
socket or Firefox blocks on a full buffer. That something cannot be the plugin,
by the restriction. It can be the host, because the host is not a plugin — it
already runs a tokio runtime, already owns the provider's HTTP, already survives
between turns.

**The asymmetry is the design, not a workaround.** [RFC 0004](0004-async-tools.md)
reaches the same conclusion from the other end: the only things that can run
while the caller does not are the OS and the runtime, and both belong to the
host. Detaching a *tool* is core's job and needs no capability; owning a
*session* is a capability, and it is this one.

---

## 1. Plugin ABI and registration

**1.1 — registration.** One manifest export listing every node, read before
anything is instantiated (RFC 0002 §Registering more than one node). A tool node
carries what `Tool` already requires:

```wit
record tool-decl {
    name:        string,        // host prefixes with the config block key
    description: string,
    parameters:  string,        // JSON Schema, as a JSON document
}
```

**1.2 — is invocation async from the host's side?** Yes, and it already is:
`async fn run(&self, args, ctx) -> ToolOut`. A guest export that parks in a host
call suspends its fiber; the host runs everything else. That is the status-bar host's shape and
RFC 0002 adopts it.

**1.3 — multiple host calls in one invocation?** Yes. One tool call may open a
session, send three commands and read events. Each is a separate brokered call
and each parks.

**1.4 — failures, three kinds, kept apart.** This matters because the agent's
rule is that tool failure is *data*:

| kind | who sees it | shape |
|---|---|---|
| tool failure — nav timed out, selector missing | the model | `ToolOut { is_error: true }` |
| capability failure — grant denied, session gone | the model, as a tool failure, and the user, as a note | as above, plus an `Event` |
| trap / OOM / deadline | the user, never the model as prose | plugin disabled, `ToolOut::err` naming the plugin |

A trap must not read to the model as "the website was down". It reads as "the
`browser` plugin failed and is disabled", which is a different sentence and a
different next action.

**1.5 — duplicate tool names.** Rejected at load, naming both claimants.
`Registry::register` is a `BTreeMap::insert` today, so the second silently wins;
RFC 0002 records that as unresolved and this RFC decides it. Registration returns
a `Result` and a collision is a startup error, because the failure mode otherwise
is a plugin telling the model to call a tool that belongs to someone else.

**1.6 — one code path for native and WASM.** Yes. See C above.

---

## 2. Persistent state and handles

**2.1 — does a tool instance survive across invocations?** Yes: one instance per
`(module, seam, agent)` per RFC 0002, and a tool node is in no seam, so one per
`(module, agent)`. It survives for the life of the agent.

**2.2 — may a guest hold a resource handle across exports?** **No.** Value-in,
value-out stays, and this is the load-bearing decision of the whole RFC.

What crosses is an **opaque id** — a string the host minted, meaningless outside
the host's table, safe to persist in `kv`, safe to log, and impossible to
dereference into host memory. A component-model `resource` handle across exports
would be a shared handle, which breaks the property `writes` enforcement rests
on (RFC 0002 §What a node declares: *"possible only because the boundary is
copy-in/copy-out"*) and reintroduces exactly the lifetime question A cannot
answer.

**2.3 — reclamation.** The host owns the session; the guest owns nothing. So
"who reclaims it after a trap" has one answer everywhere: **the host, from its
own table, without asking the guest.** §3 has the path for each way a session
can end.

**2.4 — where session ids map.** A host table keyed by
`(config-block, agent, session-id)`, holding the process handle, the transport,
the event queue and the last-use timestamp.

**2.5 — reconnect after a bruh restart?** No. **Sessions are ephemeral across
process exit, deliberately.** A browser holding cookies and a logged-in profile
that outlives the agent that opened it is a surprise the user did not ask for,
and a reconnect path means a discovery protocol, a liveness check and a
version-skew story for a feature nobody requested. `--resume` reconnects nothing;
the tool reports the session is gone and the model opens another.

**2.6 — scope.** By `(config-block, agent)`. Not by plugin, or two installs of
one module share a browser; not by session, or two agents in a tree share one.
Explicit sharing is a later grant, not a default.

---

## 3. Process lifecycle

**3.1 — can a WASM plugin launch an executable?** No, under any option here. A
launches processes and is rejected; B and C put the process in the host.

**3.2–3.3 — if `exec` is added.** RFC 0002 now names `exec` as what the
long-lived-handle item actually needs. If it lands, the grant names an exact
program and constrains argv, env, cwd and inherited descriptors — the same
per-resource granularity `http` uses for hosts — and it returns **captured output
after exit, not a durable child handle.** A durable child handle is A wearing a
smaller name.

**3.4 — who kills Firefox.** The host, on every path, because the host is the
only thing present on every path:

| path | what runs |
|---|---|
| graceful shutdown | `shutdown` hook, then supervisor drop |
| plugin disabled | supervisor drop for that config block |
| deadline | supervisor kills the session, session marked poisoned |
| guest trap / OOM | supervisor drop; the guest is gone and owed nothing |
| Escape | see §6 — the *command* is cancelled, the session survives |
| host crash | nothing runs; see below |

Each session is a process **group**, killed as a group. Firefox spawns content
processes and killing the parent alone leaves them.

Host crash is the honest gap: nothing runs, and a `SIGKILL`ed bruh leaves a
Firefox behind. Mitigation is a pid file per session under the session
directory and a sweep at next startup, which is what the questionnaire's own
"host crash" row implies and what every process supervisor ends up doing.

**3.5 — fresh profile.** Yes, and it is a requirement rather than a nicety: a
temporary directory per session, `0700`, removed with the session. Reusing the
user's real Firefox profile would hand page JavaScript the user's cookies for
every site they have ever logged into.

**3.6 — who installs Firefox.** The host, or the user. Never guest authority.
See §10.

---

## 4. Transport and events

**4.1 — does `http` cover WebSocket?** **No, and it should not be stretched to.**
RFC 0002's `http` is chunked `open`/`read`/`close` — a request/response shape
borrowed from the status-bar host, correct for what it does and structurally unable to express
full duplex. Bolting frames onto it would give one capability two lifetimes and
two failure models.

The transport belongs to the session, not to the plugin. **A plugin never speaks
WebSocket.** It sends a command value and reads events; whether the host is using
BiDi over a socket, JSON-RPC over stdio, or something else is the session kind's
business. That is what makes one capability serve browsers, MCP and LSP.

**4.2 — alive while no guest runs?** Yes. Host-owned, host-driven.

**4.3 — who drains.** A host actor per session, continuously, from the moment the
session opens. This is the question that decides the architecture: nothing else
in the design is allowed to run then.

**4.4 — how a later call consumes what arrived.** `session-drain(id, max)`
returns queued events and removes them. A tool call typically drains, then sends
its command, then waits for the response.

**4.5 — bounded queue and overflow.** Bounded, per session, configurable, with a
default in the low thousands. **Overflow drops oldest and counts.** The count
rides on the next drain, so a plugin can tell the model "412 events were dropped"
rather than silently reasoning about a partial history. Dropping newest would
lose the event that just mattered; blocking would let a page's event storm wedge
the tool.

**4.6 — correlating responses with events.** The host does it. A command gets an
id; the actor matches the reply and routes everything else to the queue. A plugin
that had to do this itself would be reimplementing the transport, which is §4.1's
whole point.

**4.7 — is loopback separately grantable?** Yes, and it must be. A session's
transport is not a plugin `http` grant at all — the plugin never dials it — but
where the *browser* may navigate is a separate grant with its own vocabulary
(§7).

---

## 5. Concurrency and re-entrancy

**5.1–5.2 — two browser calls at once for one agent.** `Agent::run` runs a tool
batch sequentially and says why:

> *"Sequential on purpose. Parallel tool calls are a real win, but two edits
> racing on one file is a real loss, and the model has no way to tell us which
> case it is."*

So the question is moot today. If batches ever run in parallel, calls against one
**session** serialise; distinct sessions do not. Two tabs are two sessions if the
plugin opens them that way.

**5.3 — where serialisation lives.** In the host actor, not the guest. A guest
store cannot be entered twice, so a guest cannot hold a queue for its own
re-entry.

**5.4 — can the host keep doing I/O while the guest is not entered?** Yes. That
is the point.

**5.5 — a browser Tool *and* a Tool interceptor in one module.** Two instances,
because `Tool` is a kind and a seam and they are not the same store key — RFC
0002 now says so explicitly. The host descends the tool chain, the interceptor
parks in `next`, and the host then enters the module's tool node; that is safe
only as two stores, and wedges on a borrow if an implementer keys both off the
word.

---

## 6. Deadlines and cancellation

**6.1 — is browser time exempt from guest limits?** Yes, on the rule RFC 0002
already states: the wall clock bounds **guest execution**, and a brokered host
call is exempt while parked. A 90-second navigation burns no guest CPU and no
epoch — the fiber is suspended.

**6.2 — who owns the operation timeout.** Three layers, and they nest:

- **host policy** — the outer bound, per session kind, not overridable upward;
- **the plugin** — a shorter one it chooses;
- **the model** — a shorter one still, in the tool arguments.

The innermost wins and nothing may raise the outer. This is the sizing rule from
RFC 0002 §What WASM binds applied one level out: *the outer budget must dominate
what it contains*.

**6.3 — does cancellation reach the pending BiDi command?** Yes, and it has to.
Cancellation in this codebase is **drop**: Escape drops the turn future and the
in-flight `run` dies at its next await point, with no async cleanup ever polled
again. So the session actor holds the pending command, not the tool future, and a
drop signals the actor rather than relying on the tool to unwind.

**That constraint is worth stating loudly for C:** a native browser tool must do
its cleanup in `Drop`, because there is no guarantee it is polled again. Anything
requiring `await` to clean up will not run.

**6.4 — is the session usable after cancellation?** Yes if the cancel was
acknowledged, no if it was not. An unacknowledged cancel leaves the session
**poisoned**: the next call reports it and offers a reset rather than issuing a
command into a connection whose state nobody knows.

**6.5 — hung Firefox.** The actor's own health check — a cheap BiDi round trip on
a timer — marks the session dead, kills the group and surfaces it. The failure
mode to avoid is the advertised tool that silently never returns, which is worse
than a tool that says it is broken.

---

## 7. Capability and security

**7.1 — the grant.**

```toml
[plugins.browser]
path    = "~/.bruh/plugins/browser.wasm"
session = [{ kind = "browser", navigate = ["*.example.org", "*.example.com"] }]
```

`session` names the kind, and the kind names its own constraints. Not `browser =
[hosts]`, because the capability is not browser-shaped.

**7.2 — navigation grants versus subresources.** Grant the **navigation** host,
allow its subresources. Constraining every CDN, font host and auth redirect a
real page pulls is a rule nobody can write correctly and everybody ends up
setting to `*`. A grant that is always widened to `*` is worse than an honest
coarse grant, because it looks like a control. Subresource policy, if it is ever
wanted, is the browser's own content blocking, not a bruh grant.

**7.3 — is `evaluate` browser authority or host authority?** **Browser
authority, and the boundary is load-bearing.** Page JavaScript runs in the page.
It reaches the DOM and the page's origin; it does not reach the filesystem, the
plugin's `fs` preopens, `kv`, or anything else in the capability table. The
bridge passes JSON values, never callbacks and never handles. Any design where
`evaluate` can touch a preopen is a design where a visited web page can read the
user's notes directory.

**7.4 — downloads.** Off by default. On, they go to a session-scoped directory
the host owns and nothing else can name — not to a plugin `fs` preopen, because
`fs` is read-only in RFC 0002 and making it writable to serve downloads would
widen a grant used by unrelated plugins.

**7.5 — screenshots.** Both, by blob id (§8). Bytes never cross into linear
memory unless the plugin asks for them.

**7.6 — credentials, cookies, profiles.** A profile is a session-scoped temporary
directory and dies with it. If persistent profiles ever land, they are a distinct
grant, visible in config, because "this plugin keeps you logged in to sites
between sessions" is something a user must be told before installing it — the
same rule RFC 0002 applies to `kv = "global"`.

**7.7 — is one tool call logged as one tool call?** Yes. The model asked for
`click`; the log records the `click` call and its result. The host capability
calls underneath are the plugin's business and appear as plugin activity, not as
tool calls the model made. **The log records what the model did and what actually
happened**, and RFC 0002's rule applies unchanged: whatever a node substitutes on
its way past, the log keeps both.

---

## 8. Size and output

**8.1 — megabyte snapshots.** They stay in the host. A capability call returns a
**blob id plus metadata**:

```wit
record blob {
    id:        string,
    bytes:     u64,
    truncated: bool,
}
```

The guest may read a slice, ask the host to write it to an approved path, or hand
the id back in another call. A 4 MB accessibility tree never has to enter a
guest's linear memory, which is the ceiling §What WASM binds worries about and
the one place a real plugin gets near it.

**8.2 — where limits are enforced.** In the host, at the boundary that produced
the bytes. A guest-side cap is a cap after the copy, which is the copy the cap
exists to prevent.

**8.3 — screenshots outside guest memory.** Yes, by blob id.

**8.4 — explicit truncation.** `truncated: bool` on the blob, and the tool's text
result must say so in words. A model that mistakes a partial snapshot for a whole
page will confidently report that an element is absent. This is the same rule
RFC 0002 applies to dropped events and to compaction: **losing must be
observable.**

**8.5 — structured output.** Not today. `ToolOut` is `{ text: String, is_error:
bool }`, and a browser wants structure and blob references. That is a change to
core and to RFC 0002 — see §9.

---

## 9. Shutdown and failure isolation

**9.1 — is `shutdown` guaranteed?** Only on graceful exit. RFC 0002 says so and
this RFC does not improve it.

**9.2 — what runs when it cannot.** Host-owned cleanup: the supervisor's `Drop`
kills each session's process group. Because the host owns the processes, the
guest's death is irrelevant to cleanup — which is the strongest argument for B
over A, and the reason A cannot be made safe by adding hooks.

**9.3 — blast radius of a browser crash.** The session, then the plugin. A dead
session is reported to the model as a tool failure it can retry; a guest that
traps disables that plugin only, per RFC 0002's per-plugin failure rule.

**9.4 — reinitialise after a crash?** Yes. Sessions are cheap and ephemeral by
§2.5, so "open another" is the ordinary path rather than a recovery mode.

**9.5 — `--no-plugins`.** Starts a process with no plugins and therefore no
sessions. It does not clean up a previous process's leaks; the startup sweep in
§3.4 does that, and it must run under `--no-plugins` too, or the escape hatch
cannot clean up after the thing it exists to escape.

**9.6 — diagnostics when Firefox is missing.** At `init`, not on first
`navigate`. RFC 0002 §A node's life makes `init` the place to fail loudly, and a
missing browser is exactly that: the user learns at session start, with the path
that was tried and the version that was wanted.

---

## 10. Packaging

**10.1** — yes, a declared version range.
**10.2** — the host or the user, never the guest. A plugin that can download and
execute a binary is A by another route.
**10.3** — yes: a pinned managed browser, with an explicit system-path override
in config.
**10.4** — no platform binaries in a plugin package. A `.wasm` is portable and a
package that carries an ELF is not a plugin, it is an installer.
**10.5** — two version numbers, negotiated separately: the plugin ABI, and each
session kind's schema. A browser capability that gains a field should not
invalidate a plugin that never touches it.

---

## The WIT sketch

```wit
// Registration — one list, read before anything is instantiated.
record node-decl {
    name:   string,
    kind:   node-kind,               // interceptor, transform, gate, tool
    seam:   option<seam>,            // none for tool, gate, segment
    needs:  list<need>,
    writes: list<slot>,
}
manifest: func() -> list<node-decl>
init:     func(settings: string, identity: identity)

// A tool invocation. JSON in, structured out.
tool-call: func(name: string, args: string) -> tool-result
record tool-result {
    text:     string,                // what the model reads
    is-error: bool,
    data:     option<string>,        // optional structured JSON
    blobs:    list<blob>,
}

// The session capability. Nothing here is browser-shaped.
session-open:  func(kind: string, config: string)
                 -> result<string, session-error>
session-call:  func(id: string, command: string)
                 -> result<string, session-error>
session-drain: func(id: string, max: u32)
                 -> result<drained, session-error>
session-blob:  func(id: string, blob: string, offset: u64, len: u32)
                 -> result<list<u8>, session-error>
session-write: func(id: string, blob: string, path: string)
                 -> result<_, session-error>
session-close: func(id: string)
                 -> result<_, session-error>

record drained {
    events:  list<string>,           // JSON documents
    dropped: u32,                    // overflow count since the last drain
}

variant session-error {
    denied(string),                  // no grant
    gone(string),                    // session died
    poisoned(string),                // cancelled and unacknowledged
    timeout(string),
    failed(string),
}
```

Every value is a string or a scalar. No handles, nothing that outlives a call
except an id the host can look up and revoke.

---

## The acceptance scenario, walked

| # | step | guest | host | owner | grant | timeout | cleanup | log |
|---|---|---|---|---|---|---|---|---|
| 1 | load | manifest read, `init(settings, identity)`; browser presence checked | registry entry, no process | — | `session` declared | init deadline | fail at init | plugin loaded, version |
| 2 | first `navigate` | tool export entered, holds no session yet | — | — | checked against `navigate` list | tool call begins | — | `browser` call with args |
| 3 | Firefox launched | parked in `session-open` | temp profile `0700`, random port, process **group** | host | `session.kind = browser` | host open timeout | group kill on failure | note: session opened |
| 4 | BiDi session + tab | still parked | actor draining from now on | host | — | — | — | — |
| 5 | call returns | id in `&mut self`, mirrored to `kv` | process, socket, queue alive | host | — | — | — | tool result |
| 6 | events while thinking | **nothing** — no guest runs | actor queues, counts overflow | host | — | — | — | nothing |
| 7 | `snapshot`, oversized | receives blob id + `truncated: true` | bytes held host-side | host | — | — | blob dropped with session | result **says** truncated |
| 8 | `click` by ref | ref is a string from step 7 | actor correlates reply | host | — | innermost of three | — | tool call and result |
| 9 | navigation over the guest deadline | parked, **exempt** | actor waits under host policy | host | — | host policy bounds it | poison on breach | note if it breached |
| 10 | Escape during `evaluate` | future dropped, never polled again | actor signalled, cancels the command | host | — | — | `Drop`, not `await` | interrupt recorded |
| 11 | shutdown | `shutdown` hook if graceful | supervisor drops, kills each group | host | — | — | pid sweep next start | session closed |

Row 6 is the row that decides the architecture, and row 10 is the row that
decides the implementation.

---

## What must change in RFC 0002

1. **`ToolOut` gains structure.** `{ text, is_error }` cannot carry a blob id or
   a JSON result. Core change, and it touches the tool spec.
2. **Duplicate tool names become a load error.** Listed as unresolved there;
   decided here.
3. **`session` joins the capability table**, phase after `spawn`.
4. **Long-lived handles stop being unresolved** and become "host-owned sessions,
   never guest handles", with this RFC as the reference.
5. **`exec`, if it lands, returns output after exit** and not a child handle —
   worth writing down before someone reads the `exec` mention as permission to
   design A.
6. **`init` gains a failure contract**, since a missing browser has to fail there
   and RFC 0002 only says a plugin *should* fail loudly.

---

## The proof of concept

Before any of this is real, one test, and it does not need a browser:

> A fake session kind — an echo actor with a bounded queue — opened by a guest,
> kept alive across **two** tool invocations, producing an unsolicited event
> between them that the second call drains. Then a guest that **traps** while
> holding the session, and an assertion that the actor is gone, the queue is
> freed, and the table has no entry.

That test exercises rows 5, 6 and 10 — the three that no amount of design
settles — and it fails today for the honest reason: there is no session table to
assert about.

---

## Unresolved

- **Sharing a session between agents.** §2.6 scopes per agent; a supervisor
  agent wanting its children to share one browser has no way to ask.
- **Backpressure onto the model.** The queue drops and counts, but nothing slows
  a page generating events faster than turns consume them.
- **Whether `session-call` should stream.** A long BiDi command returns once; a
  download or a video capture wants progress, and RFC 0002's chunked `http` shape
  would be the model to copy.
- **Cost accounting.** A browser session burns wall time and memory and appears
  in no counter, while `docs/specs/token-accounting.md` accounts for everything a
  provider bills. A tool that holds resources for minutes is not free and is
  currently invisible.

# RFC 0029 — Password manager integration and out-of-band secret transport

**Status:** implemented; the design of record is [`docs/specs/secrets.md`](../specs/secrets.md).
The `bw`/`rbw` CLI drivers proposed below are superseded by a native Bitwarden
server API client (see the spec's "Bitwarden implementation").

This RFC proposes a generic password-manager integration (with Bitwarden as
the primary implementation), out-of-band secret transport via opaque references
and generic tool-call middleware, `script`-mediated discovery and MCP
elicitation wiring, and unified approval/unlock across TUI, `bruh --attach`,
and `bruh web`.

---

## Problem

An agent driving Firefox (`browser`) or external tools (such as MCP servers)
frequently encounters sign-in walls, API tokens, or 2FA prompts. Today:

1. Copying a password through chat puts it into LLM context, provider requests,
   and JSONL session logs.
2. Relying solely on [browser profile imports](../specs/browser.md#the-profile-and-why-it-is-a-copy)
   requires already being signed in on a personal Firefox profile and does not
   work with `fresh_profile: true`, fresh logins, TOTP codes, or non-browser
   tools.
3. Adding bespoke credential parameters or password-manager-specific wiring to
   every tool does not scale to external tools outside our control (such as
   unmodified MCP servers).

We want an agent to:

1. **Discover** what credentials exist unattended (item names, hosts, available
   field names — never secret values).
2. **Pass** a secret handle into a tool call (first-party `browser` or an
   unmodified external tool) from `script` or direct tool calls.
3. **Require explicit human approval** at use time, resolving and injecting the
   secret **entirely inside the harness** so secret bytes never enter LLM
   context, `script` JS memory, or durable session transcripts.

---

## Decision

### 1. Discovery and unlock live in `script`, not a standalone provider tool

Rather than adding a new top-level provider tool to every request, secret
discovery lives in `script`'s host namespace (`secrets.*`, alongside `models`,
`sessions`, `agents`, and `review`; see [RFC 0017](0017-typescript-host.md) and
[scripting](../specs/scripting.md)):

- `secrets.list({ query?, origin?, vault?, kind?, limit? })` — unattended,
  read-only metadata query. Returns items containing sanitized `hosts`
  (scheme/host/port only; query strings, fragments, and `user:pass@` userinfo
  stripped), available field descriptors, and **session-scoped opaque field
  references**:

  ```json
  {
    "items": [
      {
        "name": "GitHub (work)",
        "vault": "bitwarden",
        "kind": "login",
        "hosts": ["github.com"],
        "fields": {
          "username": "bruh_secret_7f3a9c12/username",
          "password": "bruh_secret_7f3a9c12/password",
          "totp":     "bruh_secret_7f3a9c12/totp"
        }
      }
    ]
  }
  ```

  If the vault is locked, `list` returns `{ locked: true, vaults: [...] }`
  cleanly rather than failing opaquely.
- `secrets.unlock({ vault?, reason })` — prompts the human via the active
  frontend with a masked master-password input. Credentials never enter `script`
  or LLM context.
- `secrets.revoke({ ref? })` — drops cached target-scoped approvals early.

Putting discovery in `script` lets an agent navigate, read page refs, look up
matching vault entries, and call `browser.form_fill` in a single `script`
round trip, without bloating the direct tool schema.

*(Optional fallback if `script` is removed via `--only` is out of scope for v1;
`secrets.*` follows `models`/`sessions`/`agents` as a `HarnessHost` capability.)*

---

### 2. Opaque references inside `script`, resolved at the Rust tool boundary

To the TypeScript author in `script`, `item.fields.password` is just a string
passed as an ordinary tool parameter:

```ts
const [gh] = await secrets.list({ origin: "https://github.com" });
await browser.form_fill({
  fields: [
    { ref: "ref_0", value: gh.fields.username },
    { ref: "ref_1", value: gh.fields.password },
  ],
});
```

Under the hood, `gh.fields.password` is an **opaque handle**
(`bruh_secret_<session_random>/<field>`), **never** the plaintext password inside
QuickJS.

**Why opaque handles instead of returning plaintext to QuickJS + Oxc static analysis:**

1. **QuickJS runs LLM-authored code.** With `eval`, `Function`, `Buffer`,
   `Proxy`, `charCodeAt`, string reversal, and control-flow side channels,
   static AST analysis cannot reliably prove a JS string will not leak back
   through `return` or `console.log`.
2. **Execution-audit logs.** Core records `ExecutionCall { name, arguments, result }`
   for every nested `script` call into the JSONL journal and frontend
   transcript (`crates/core/src/execution.rs`). Because QuickJS only passes
   `"bruh_secret_7f3a9c12/password"`, secret bytes never reach `ExecutionCall`
   or session history.
3. **No false positives on code/docs.** Because the `<session_random>` token is
   minted in memory by `secrets.list` during this live session, literal examples
   like `"bruh_secret_..."` written in `bash`, `edit`, or `write` during normal
   coding sessions never trigger secret interception.
4. **Target-side verification before fetch.** Tools like `browser` can verify
   live page origin and TLS state before the broker ever resolves the secret
   from the vault.

If derived credential formats (such as HTTP `Basic` base64 headers) are needed
later, a declared Rust-side helper (`secrets.basicAuth(userRef, passRef)`) can
mint a derived handle without exposing plaintext to JS.

---

### 3. Tool-boundary secret wrapper and extensible output leak guard (no `core` changes)

Because opaque handles (`bruh_secret_<token>/<field>`) travel through `core`
untouched, `ExecutionCall` audit logs (`crates/core/src/execution.rs`) and
`ToolGate` (`crates/core/src/gate.rs`) never see secret bytes, and **`crates/core`
requires no new interceptor seam**.

Instead, substitution and output guarding live at the tool boundary using the
existing `Tool` trait:

- **Generic `SecretToolWrapper` (`impl Tool` in `crates/secrets`):** wraps
  `Arc<dyn Tool>` at tool wiring/publication time (wrapping `Bash`, `bruh-mcp`
  tools inside `crates/mcp/src/output.rs`'s spill-cap boundary, and any other
  registered tools). Note that wrapping *inside* `mcp/output.rs` (and running
  the guard inside `tools/spill.rs` or before spill writes) ensures oversized
  outputs never flush unredacted secrets into `/tmp/bruh-mcp-*.txt` or
  scratchpad spill files.
- **Secret-aware native tools (`browser`):** `Browser::with_secrets(...)`
  handles `bruh_secret_*` references directly inside `crates/browser` (so it
  can inspect live Firefox origin and TLS state before prompting or fetching),
  and runs the same `SecretOutputGuard` on its result.
- **`NodeHost` guard in `crates/script`:** Node `fs` and `child_process`
  operations inside `script` bypass `Tool::run` via `admit_fs_paths` and
  `admit_spawn`. `NodeHost` rejects active `bruh_secret_*` handles with a
  clear error (`ERR_ACCESS_DENIED` / guidance to use `tools.call` when
  intentional).

When `SecretToolWrapper` or `Browser` detects one or more live
`bruh_secret_<token>/<field>` handles in a tool call's arguments:

1. **No tool is categorically blocked** (`browser`, unmodified `mcp.*` servers,
   `bash`, etc. can all consume a handle if the human approves).
2. **Unified approval and resolution:**
   - **`Browser`:** verifies `!ignore_https_errors` and live tab/focused-frame
     origin, then triggers the `SecretBroker` approval prompt.
   - **`SecretToolWrapper` (`mcp.*`, `bash`, etc.):** batches all handles in
     the call into **one** human approval prompt (or hits an active cached
     approval), resolves `Zeroizing<String>` from `VaultProvider` right at call
     time, substitutes into cloned arguments (supporting both standalone values
     and interpolated strings like `"Bearer bruh_secret_..."`), drops the input
     buffer immediately after dispatch, and inspects `Done` before returning.
3. **Extensible output leak guard (`SecretOutputGuard`):**
   Every tool call that substituted a secret runs `SecretOutputGuard` over
   `Done` (`text`, `value`, `metadata`, errors) **before** the result reaches
   `script` / LLM context **and before spill files are written**:

   ```rust
   #[async_trait]
   pub trait SecretOutputGuard: Send + Sync {
       async fn inspect(&self, ctx: &GuardContext<'_>, output: &Done) -> GuardVerdict;
   }
   ```

   - **V1 (`DeterministicLeakGuard`):** Checks for exact substring (for secrets
     above a minimum length, e.g. 6 characters, with special care around short
     numeric TOTP codes), URL-encoded, Base64 (standard and URL-safe), and
     lowercase/uppercase Hex representations.
   - **Action on match (`GuardVerdict::Block`):** Discards the output, images,
     and any spill file, and returns an actionable tool error to the LLM
     (e.g. *"tool output was blocked because it contained a leased secret;
     re-run without echoing credentials, headers, or verbose dumps"*).
   - **Extensible:** Later ML-based or semantic guardrails plug into the same
     `SecretOutputGuard` trait without changing tool wrappers or vault code.

*(Honest caveat: deterministic output checks do not defeat an adversarial
external tool that arbitrarily transforms a secret, e.g. reversing or XORing
it; therefore the approval prompt clearly identifies external tools, and
`bash`/external tools warn that they receive plaintext.)*

---

### 4. Generic `VaultProvider` trait and Bitwarden implementation (`crates/secrets`)

A new `bruh-secrets` crate defines the backend-neutral interface:

```rust
#[async_trait]
pub trait VaultProvider: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> &'static str; // e.g. "bitwarden"

    async fn status(&self) -> Result<VaultStatus>;
    async fn unlock(&self, credential: Option<Zeroizing<String>>) -> Result<()>;
    async fn lock(&self) -> Result<()>;
    async fn sync(&self) -> Result<()>;

    /// Unattended metadata only. Never returns secret values.
    async fn list(&self, filter: &ListFilter) -> Result<Vec<VaultItemSummary>>;

    /// Richer metadata shown ONLY to the human in the approval prompt
    /// (e.g. plaintext username and saved URIs to disambiguate accounts).
    async fn inspect_for_approval(&self, id: &str) -> Result<ApprovalItemView>;

    /// Invoked only at injection time after approval. TOTP is computed fresh.
    async fn resolve_field(&self, id: &str, field: &str) -> Result<Zeroizing<String>>;
}
```

#### Bitwarden primary implementation (`bw` CLI)

1. **Bitwarden's encryption model:** Bitwarden encrypts the entire local vault
   (`data.json`), including item names and URIs. Unattended `list` works once
   the vault is unlocked; when locked, `list` reports `locked: true` so the
   agent can request unlock via `secrets.unlock` or the user can unlock in UI.
2. **Process-private session key:**
   - `bw unlock --raw` receives the master password exclusively over `stdin`
     (`Stdio::piped()`), never in CLI arguments.
   - `BW_SESSION` is held in memory as `Zeroizing<String>` inside the
     Bitwarden provider — never written to disk, config, or `bruh`'s own
     process environment.
   - Subprocesses receive `BW_SESSION` via `cmd.env(...)` (never `--session`,
     which exposes it in `/proc/<pid>/cmdline`), run under
     `bruh_core::process::Group`.
   - If `BW_SESSION` was present in `bruh`'s startup environment, `bruh`
     captures it into the Bitwarden provider and **strips `BW_SESSION` from
     `bash` and `mcp.<name>.stdio` child environments** so subprocesses cannot
     read it from `env`.
   - **`bw serve` is avoided by default**, because it opens an unauthenticated
     localhost HTTP endpoint reachable by any local process.
3. **Latency & freshness:** Cache the non-secret `Vec<VaultItemSummary>`
   index in memory while unlocked (invalidated on `lock`, `sync`, or short TTL)
   so `secrets.list` avoids repeated ~1s Node CLI startups. `resolve_field`
   always calls `bw get item <id>` / `bw get totp <id>` at injection time so
   TOTP codes are fresh and plaintext is never cached.
4. **Optional `rbw` driver:** Behind the same `VaultProvider` trait (`driver:
   bw | rbw`), supporting `rbw` (`rbw-agent` + `pinentry`) for users who prefer
   it, while documenting that `rbw-agent` uses a user-shared Unix socket rather
   than `bruh`-private `BW_SESSION` isolation.
5. **Username confidentiality:** Unattended `list` withholds `username` by
   default (configurable `expose_usernames: false | "masked" | true`, default
   `false`), exposing `"username"` as an injectable field ref while showing the
   plaintext username to the human in the approval prompt (`ApprovalItemView`)
   so identically named entries are unambiguous.

---

### 5. Firefox (`crates/browser`) direct injection & DOM invariants

`Browser::with_secrets(Arc<dyn SecretResolver>)` (optional; inherited by
`Browser::fork` and `fork_for_agent`):

1. **Accepted actions:** `form_input`, `form_fill`, and `type` (essential for
   cross-origin login iframes where `read_page` issues no `ref` and the agent
   clicks `(x, y)` to focus first). Any active `bruh_secret_*` handle in
   `navigate`, `eval`, or non-text controls (`<input type="file">`, `<select>`,
   `<input type="checkbox">`) is refused before touching Firefox.
2. **TLS guard:** Secret injection into an `https://` origin is **refused** if
   Firefox was launched with `ignore_https_errors: true`.
3. **Live origin verification before prompt:**
   - Under `self.operation` lock, read the **actual target document origin**:
     `el.ownerDocument.location.origin` for `ref` actions, or `window.location.origin`
     inside the resolved `focused_context` for `type` without `ref` (so a
     cross-origin iframe checks the frame's origin, never the outer tab's).
   - Release `self.operation` while awaiting human approval (so live-view
     `take_control` never stalls behind an open approval prompt; see
     [RFC 0026](0026-browser-live-view.md)).
   - After approval, re-acquire `self.operation`, **re-verify the target
     origin has not navigated away**, and only then fetch `Zeroizing<String>`.
4. **Zero-leak BiDi dispatch, readback, and DOM redaction:**
   - Suppress payload logging on `input.performActions` calls carrying secrets.
   - `edit_text_control` performs its verification readback comparison in Rust
     memory and **never** includes the secret value or character length in
     success or error strings (`"(secret field, not shown)"`).
   - Add the targeted element to a page-side `WeakSet` (`__bruhInjectedSecrets`
     alongside `__bruhRefs`), wired into `SENSITIVE_FIELD` (`crates/browser/src/refs.rs`,
     `element_at`, and `live/recorder.js`). Subsequent `read_page`, `text`,
     `element_at`, and human takeover recordings redact even `<input type="text">`
     fields (such as TOTP codes, usernames, or revealed passwords).
   - *(Documented boundary: once injected into a page's DOM, that origin's own
     scripts can read `.value`, and screenshots of visible `<input type="text">`
     controls show rendered pixels, matching the payment-field rule in
     [browser](../specs/browser.md#refs-addressing-an-element-not-a-pixel).)*

---

### 6. Approval UX & Lease Caching

When `SecretToolWrapper` or `Browser` requests approval, the human sees:

- **Agent:** `root` or child agent name.
- **Target:**
  - For `browser`: `Browser · https://github.com`, plus a host-match badge:
    `✓ Matches saved URI (github.com)`, `⚠ Origin does NOT match item URI`,
    `⚠ Item has no saved URIs`, or `⚠ INSECURE HTTP`.
  - For external tools (`mcp.*`, `bash`, etc.): tool/server name, transport
    (`stdio` vs `https://...`), sanitized call summary, and a plain warning
    that the target receives plaintext.
- **Vault & item:** vault ID, item name, folder, plaintext username (human-only),
  and requested fields (e.g. `username, password, totp`).
- **Actions:**
  - **Approve once** (valid only for this single tool call).
  - **Approve for session / 5m** (caches an in-memory `SecretLease` scoped to
    `(owner_agent, vault, item_id, target/origin)`, allowing multi-page
    username → password → fresh TOTP sign-ins without prompting three times;
    revocable any time).
  - **Deny** (with optional short reason returned to the model as tool failure
    data).

Approval prompts hold an RAII `Drop` guard: cancelling the turn (Escape / Stop),
deleting an agent, or shutting down immediately withdraws the pending prompt.

---

### 7. Script-Mediated MCP Elicitation

`rmcp` (`3.3.0`) supports MCP `elicitation/create` in Form mode (`ElicitationCapability.form`)
and URL mode (`ElicitationCapability.url`). Currently `bruh-mcp` does not advertise
elicitation ([mcp](../specs/mcp.md#current-boundary)).

When `bruh-mcp` enables `ClientHandler::create_elicitation`:

1. **Default (unhandled):** An `elicitation/create` request routes to the
   frontend prompt coordinator, where the human answers the form (with a
   **"Fill from Bitwarden"** picker on form fields) or opens the URL.
2. **Script-mediated (`elicit: "script"`):** An MCP call inside `script` may
   opt into handling elicitation in TypeScript as an `async/await` loop over
   `Host::call` (preserving `rquickjs` interpreter-admission release while
   waiting; see [scripting](../specs/scripting.md)):

   ```ts
   const [gh] = await secrets.list({ origin: "https://github.com" });
   let step = await acme_mcp.connect({ workspace: "prod" }, { elicit: "script" });

   while (step.elicit) {
     if (step.elicit.mode === "form") {
       step = await elicitation.respond({
         id: step.elicit.id,
         action: "accept",
         content: {
           username: gh.fields.username,
           token: gh.fields["field:api_token"],
         },
       });
     } else {
       step = await elicitation.promptHuman({ id: step.elicit.id });
     }
   }
   return step.result;
   ```

   - `step.elicit` carries only non-secret metadata (`id`, `mode`, `message`,
     `schema` / `url`).
   - `elicitation.respond` runs through the **exact same `SecretBroker`
     approval and resolution boundary**: any `bruh_secret_*` handle in `content`
     triggers human approval (or uses an active target lease), resolves in Rust
     memory into `ElicitResult.content`, and sends directly to the MCP server
     without entering QuickJS or LLM context.
   - Requires single active elicitation-capable call per MCP connection (already
     true for `bruh-mcp`'s `Concurrency::Exclusive` tools).

---

### 8. Daemon, `bruh --attach`, and `bruh web` over `BruhService`

Following [RFC 0028](0028-attached-terminal.md) (`proto/bruh/web/v1/web.proto`):

- **Vault ownership:** `VaultProvider` lives on the host/daemon process
  (shared across conversations in `bruh daemon` / `bruh web` so unlocking once
  serves open conversations).
- **Broker/lease ownership:** `SecretSession` is strictly **per-conversation**
  (and per-agent), attached to `SessionAgent` in `crates/web/src/runtime.rs`
  alongside `BrowserCatalog`. Attached clients hold no secrets or handles.
- **Stream updates (`Watch`):** `Conversation` watches `secrets.subscribe()`
  (same pattern as `watch_browsers`) and publishes `SecretState` (`vaults`,
  `pending_requests`, `active_leases`) in `Snapshot` and `WatchResponse.update`.
  Multiple watchers (`bruh web` + `bruh --attach`) stay synchronized; on
  detach/reattach or refresh, the new `Watch` snapshot immediately restores
  any pending approval prompt.
- **Unary RPCs on `BruhService`:**
  - `ResolveSecretRequest(conversation_id, request_id, decision, deny_reason?)`
    — first resolver wins atomically; `Watch` removes the prompt from all other
    watchers.
  - `UnlockVault(conversation_id, vault, master_password)` — zeroized
    immediately server-side after `VaultProvider::unlock` (protected on Unix
    socket by `0600` + `SO_PEERCRED`, and on HTTP by cookie auth + `Host` +
    same-origin `Origin` check + Tailscale/loopback policy).
  - `LockVault`, `SyncVault`, `RevokeSecretLease`.
- **TUI seam (`crates/tui/src/link.rs`):** Add a synchronous/future-backed
  `SecretControl` trait (matching `Queue`, `CommandSource`, `McpControl`) so
  `crates/tui` renders a non-destructive approval/unlock overlay (preserving
  chat drafts) and a `:secrets` panel ([panels](../specs/panels.md)) identically
  for in-process TUI and `bruh --attach`.
- **ACP / Plain / One-shot:**
  - ACP maps approval requests to `session/request_permission` where available
    and requires pre-unlocked vaults (or fails with an actionable diagnostic).
  - Non-interactive one-shot / `--plain` without a TTY fails closed (`"cannot
    request secret approval in non-interactive mode"`), never auto-approving.

---

## Configuration

Add a **Managed** `secrets` section to `crates/config/src/schema.rs`
([configuration](../specs/configuration.md)):

```yaml
secrets:
  default_ttl_secs: 300
  vaults:
    bitwarden:
      type: bitwarden
      driver: bw              # "bw" (default) or "rbw"
      binary: /usr/bin/bw     # optional explicit path
      expose_usernames: false # false | "masked" | true
```

- Value-compared: unrelated config edits leave unlocked vault sessions and
  active leases intact; editing `secrets` revokes active leases on retirement.
- When `secrets` is omitted, auto-detect `bw` on `PATH` unless `--no-secrets`
  is passed.

---

## Phasing and Verification

1. **Phase 1 — `crates/secrets`, `script`, `browser`, `SecretToolWrapper`, TUI/Daemon/Web:**
   - `VaultProvider` + `bw` CLI driver + `SecretBroker` + `SecretToolWrapper` +
     `SecretOutputGuard` in `crates/secrets` (`crates/core` untouched).
   - `secrets.*` in `crates/script` + `NodeHost` guard for Node `fs` / `child_process`.
   - `SecretToolWrapper` wired around `Bash` (`crates/cli`) and `bruh-mcp` tools
     inside `crates/mcp/src/output.rs`.
   - `Browser::with_secrets` in `crates/browser` (origin + TLS guard + `WeakSet`
     redaction + zero-echo readback).
   - `proto/bruh/web/v1/web.proto`, `crates/web`, `crates/cli/src/attach.rs`,
     and `crates/tui` approval/unlock UI & `:secrets` panel.
2. **Phase 2 — MCP elicitation + `script` elicitation loop:**
   - `ClientHandler::create_elicitation` in `crates/mcp` + human fallback UI +
     `elicitation.respond` / `elicitation.promptHuman` in `crates/script`.

**Testing (no network, no real vault):**
- Fake `bw` shell script binary verifying stdin unlock, `BW_SESSION` absent
  from `/proc` cmdline and stripped from `bash`/`mcp` child envs, metadata
  sanitization, and fresh TOTP resolution.
- Unit/integration tests for `SecretToolWrapper`, `NodeHost` `fs`/`spawn`
  guards, `SecretOutputGuard` (exact, URL-encoded, Base64, Hex blocking and
  spill-file prevention), RAII `Drop` prompt cancellation, and lease expiry.
- `bruh-browser` tests (with `FakeFirefox` + ignored real Firefox) for
  `form_input`, `form_fill`, `type` in cross-origin iframes, origin mismatch
  refusal, `ignore_https_errors` refusal, and `WeakSet` redaction across
  `read_page`, `text`, and `recorder.js`.
- `bruh-web` + `attach` + TUI ratatui-buffer tests for `Watch` `SecretState`
  synchronization, concurrent resolver race, reconnect recovery, and masked
  unlock input.

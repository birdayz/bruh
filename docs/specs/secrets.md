# Secrets and password manager integration

Generic password-manager integration (Bitwarden primary), opaque secret handles
for `script`, tool-boundary approval and substitution, direct Firefox form
injection, and extensible output leak detection. See [RFC 0029](../rfcs/0029-secrets.md).

Status markers: **implemented** — the code does this and there is a test.
**intended** — specified, not yet built.

---

## Core invariants

1. **Secrets never enter LLM context or durable logs.** Plaintext secret values
   never appear in tool arguments recorded to JSONL, `ExecutionCall` audit
   entries, `ToolGate` requests, `Done::text`, `Done::value`, error messages,
   spill files, or QuickJS guest memory.
2. **Unattended discovery, human-approved use.** Listing vault entries returns
   metadata and session-scoped opaque handles (`bruh_secret_<token>/<field>`)
   only. Resolving any secret value requires explicit human approval (or an
   active, target-scoped in-memory approval lease created by the human).
3. **No `core` coupling.** `bruh-core` remains agnostic of vaults, Bitwarden,
   secret handles, and approval UIs.

---

## Architecture (`crates/secrets`)

**implemented.**

### Generic `VaultProvider`

All vault backends implement `VaultProvider`:

- `status()` → `Unlocked | Locked { reason, can_unlock_interactive } | Unavailable(reason)`
- `unlock(credential: Option<Zeroizing<String>>)` / `lock()` / `sync()`
- `synced_at()` → when a vault that caches its items last fetched them (`None`
  for a locked vault or a backend that is always current)
- `list(filter)` → `Vec<VaultItemSummary>` (unattended metadata only: `vault`,
  `id`, `name`, `kind`, `folder`, sanitized `hosts` with query strings,
  fragments, and `user:pass@` userinfo stripped, and available field descriptors
  without values; `username` is withheld unless configured otherwise)
- `inspect_for_approval(id)` → `ApprovalItemView` (includes plaintext
  `username` and saved URIs for human review in the approval prompt only)
- `resolve_field(id, field)` → `Zeroizing<String>` (invoked only at injection
  time after approval; TOTP codes are computed fresh on each resolve)

### Bitwarden implementation

**implemented.** A native client of the Bitwarden server API for self-hosted
Bitwarden and Vaultwarden servers. Hosted Bitwarden Cloud (`bitwarden.com`,
`bitwarden.eu`) is refused at configuration and unlock time: the password login
would have to present the OAuth client identity of Bitwarden's official CLI,
which Bitwarden registers for its own applications. No `bw`/`rbw` CLI, no `bw serve`, no subprocess. Protocol details
(endpoints, KDFs, cipher string types, device headers) are specified in
`crates/secrets/README.md` and the doc comments of the code implementing them.

- **Unlock is login.** The master password (from the human's unlock prompt only)
  derives the master key via the account's KDF from prelogin (PBKDF2-SHA256 or
  Argon2id). The server receives only the master password hash; the plaintext
  password is zeroized as soon as the key and hash are derived.
- **Second factor.** When the token endpoint demands two-factor authentication,
  the vault stays locked with a pending second-factor challenge naming the
  offered providers (authenticator TOTP, email). The human submits a code through
  the same prompt surfaces; email codes are requested explicitly. Between the two
  steps only the derived master key and hash are held, zeroized, for at most five
  minutes. A new-device email verification challenge is handled the same way.
- **Memory only.** Access/refresh tokens, the decrypted user key, the private key,
  organization keys and the encrypted vault are held in memory and zeroized on
  `lock`, vault removal, or process exit. Nothing secret is written to disk; the
  only persisted file is a random per-vault device identifier (so the server does
  not treat every unlock as a new device). A restarted process must unlock again.
- **Decryption on demand.** `sync` (at unlock, when `list` finds the cache
  stale, on request) fetches the encrypted vault. Metadata needed for `list` and approval review is decrypted; secret
  fields (password, card number, hidden custom fields, notes, TOTP seed) are
  decrypted only inside `resolve_field`. TOTP codes are computed locally.
  Undecryptable organization keys or individual ciphers are skipped and counted
  rather than failing `sync`, and reported via `VaultProvider::diagnostic()`.
- **Transport.** HTTPS only (plain HTTP only to loopback, for tests), with the
  system's normal certificate validation. Errors never contain the password,
  hash, tokens, keys or decrypted values.

---

## `script` host namespace (`secrets.*`)

**implemented.** Exposed inside `script` (`AgentTools` / nested `ToolSet`) with no
standalone provider tool:

- `secrets.list({ query?, origin?, vault?, kind?, limit? })`: returns item
  metadata and **session-scoped opaque field handles**
  (`bruh_secret_<session_token>/<field>`). Returns `{ locked: true, vaults }`
  cleanly when vaults are locked, and includes `diagnostics` when any vault
  reports non-fatal sync warnings (such as skipped undecryptable entries).
  **Freshness:** before listing, every unlocked vault whose last sync
  (`synced_at()`) is older than `AUTO_SYNC_AFTER` (30 s) is re-synced, so an
  entry the human edits in the password manager reaches the agent without a
  relock. `refresh: true` forces that sync regardless of age (for "I just
  changed it"). The sync is best-effort: a failure becomes a `diagnostics`
  entry for that vault ("sync failed …; showing items from the last sync N s
  ago") and the cached items are still listed; failed automatic attempts are
  retried at most once per `AUTO_SYNC_AFTER`. Only a sync that ends the session
  (refresh grant rejected) leaves the vault locked, as in an explicit sync.
  **Handles across a sync:** an item keeps its handle token, so existing handles
  stay valid and resolve the synced value at injection time; new items and new
  fields get handles on the next `list`; a handle for a field or item removed
  on the server fails at resolve time. Leases are scoped to the item, its
  approved fields and the target, not to a value, and survive a sync.
- `secrets.unlock({ vault?, reason })`: triggers a masked master-password prompt
  in the active frontend (`TUI`, `--attach`, `web`), including `diagnostics`
  when any unlocked vault reports non-fatal sync warnings. Without `vault` it
  prompts for every interactively lockable vault that is locked; when every vault
  is already open it returns `{ status: "unlocked", vaults }` without prompting,
  so a script can call it unconditionally.
- `secrets.revoke({ ref? })`: drops cached target-scoped approvals early.

`NodeHost` in `crates/script` rejects active `bruh_secret_*` handles passed to
Node `fs` or `child_process` (`admit_fs_paths` / `admit_spawn`), since those
bypass `Tool::run`.

---

## Tool-boundary substitution and `SecretOutputGuard`

**implemented.**

- **`SecretToolWrapper` (`impl Tool`):** wraps `Arc<dyn Tool>` (`Bash`,
  `bruh-mcp` tools inside `crates/mcp/src/output.rs`'s spill boundary, etc.).
  Detects live session-minted `bruh_secret_*` handles anywhere in `args`,
  batches all handles in one call into a single human approval prompt (or uses
  an active cached approval for `(agent, vault, item, target)`), resolves
  `Zeroizing<String>`, substitutes into cloned `args` (standalone or
  interpolated strings), drops the input buffer immediately after dispatch,
  and scrubs/blocks `Done` (including `Pending::map` for deferred calls and
  spill files).
- **Nothing a later process could read unchecked:** a call with secrets
  substituted keeps no [command spool](core-tools.md#bash). Its output goes
  over pipes, so a command cut off by a restart is answered as lost, never
  reattached and never run again: the new process knows neither the handles nor
  the values its output would have to be checked against.
- **Overflow files:** output past the inline cap is written to overflow files
  while the command runs. A blocked result deletes every file it names, for the
  whole output and for each stream. A crash of bruh while such a command runs
  can leave its files behind in the scratchpad (the system temporary directory
  for a session without one); no result ever names them. A recorded file that
  cannot be read back blocks the result.
- **Extensible `SecretOutputGuard`:** runs before `Done` reaches `script`,
  LLM context, or spill files.
  - V1 `DeterministicLeakGuard` checks exact substring (for secrets ≥ 6 bytes),
    URL-encoded, JSON-escaped, Base64 (standard and URL-safe, also where the
    secret sits inside a longer encoded string, as in an HTTP Basic header),
    and Hex forms, the last two also across line breaks and spaces (wrapped
    `base64`, `od -tx1`). It reads everything a result shows: `text`, `value`,
    `metadata`, errors, spill files, the presentation and what the call did
    (commits, pushes, test reports, diffs, messages, schedules), and, for MCP,
    what an elicitation after secret arguments asks.
  - **Not inspected:** images, and any transformation not named above
    (reversed, split, encrypted or compressed output). The guard catches
    accidental echoes; it does not contain a command that means to disclose
    what it was given.
  - On match, discards output/images/spill and returns an actionable error.

---

## Firefox (`crates/browser`) injection

**implemented.** `Browser::with_secrets(Arc<SecretBroker>)` handles
`bruh_secret_*` handles natively in `form_input`, `form_fill`, and `type`:

1. Rejects non-text controls (`<input type="file">`, `<select>`, checkboxes) and
   refuses active secret handles in `navigate`, `eval`, etc.
2. Refuses injection into `https://` pages when `ignore_https_errors: true`.
3. Under `operation` lock, reads live `ownerDocument.location.origin` (for
   `ref`) or focused child `browsingContext` `window.location.origin` (for
   `type` without `ref`); releases `operation` lock while awaiting human
   approval so live-view `take_control` remains responsive; re-acquires
   `operation` and re-verifies the origin did not change before resolving
   `Zeroizing<String>`.
4. Suppresses BiDi `input.performActions` trace logging for secret payloads,
   verifies readback in Rust memory without echoing value or character length,
   and adds the target element to `__bruhInjectedSecrets` (`WeakSet` in
   `SENSITIVE_FIELD`, shared by `read_page`, `text`, `element_at`, and
   `live/recorder.js`).

---

## Frontend parity (TUI, `bruh --attach`, `bruh web`)

**implemented.**

- **Process vs. conversation ownership:** `VaultHub` lives on the host/daemon
  process; `SecretBroker` (handles, pending prompts, active leases) is scoped
  strictly per conversation and per agent.
- **`BruhService` (`proto/bruh/web/v1/web.proto`):** `SecretState` rides on
  `Snapshot` and `WatchResponse.update`; `ResolveSecretRequest`, `UnlockVault`,
  `LockVault`, `SyncVault`, and `RevokeSecretLease` are unary RPCs.
- **TUI (`crates/tui`):** `SecretControl` seam in `crates/tui/src/link.rs`
  is implemented over `BruhService` (the embedded host or a daemon), rendering non-destructive
  approval/unlock overlays (preserving chat drafts) and a `:secrets` panel. The
  full-screen renderer (`crates/tui-fullscreen-tachyonfx`) shows the same prompt
  and panel as cards over the transcript. In both, a request opens its prompt by
  itself, once no other panel or the browser view is open. Keys typed before it
  was seen, and for 400 ms after, do not answer it; keys typed for a request that
  is gone do not reach the draft. Only an answer closes the prompt: a click
  beside it does not.
- **Second factor (intended):** a vault's locked status carries any pending
  second-factor challenge (offered providers); the unlock prompt then asks for a
  code instead of the password, and can request an email code. The same
  `UnlockVault` RPC and `SecretControl` seam carry the code.
- **RAII cancellation:** Dropping an interrupted tool call withdraws its pending
  approval/unlock prompt from `Watch` and UIs immediately.
- **Bounded wait:** an approval or unlock prompt nobody answers within
  `DEFAULT_PROMPT_TIMEOUT_SECS` (3 minutes) is withdrawn the same way, and the
  waiting call fails with an error naming the item, fields and target (or the
  vault) and telling the agent to ask the human and retry. Without the bound, an
  unseen prompt blocks the call until the caller's own deadline (for example a
  script wall-time limit) cancels it, which withdraws the prompt without the
  agent ever learning that a human decision was needed.
- **Non-interactive:** non-interactive one-shot, `--plain` and `bruh review`
  sessions permit unattended `secrets.list` and fail closed immediately without
  auto-approving when a secret approval or unlock prompt is requested.

---

## Script-mediated MCP elicitation (`elicitation.*`)

**implemented.** `bruh-mcp` advertises `ElicitationCapability` (`form` + `url`)
when an `ElicitationRouter` is attached and exposes nested `elicitation.call`
and `elicitation.respond` operations inside `script`. Active `bruh_secret_*`
handles passed in `elicitation.call` arguments or `elicitation.respond`
`content` go through `SecretBroker` approval/substitution and `SecretOutputGuard`
inspection without entering QuickJS or LLM context. Per-server elicitation
slots exclude concurrent `elicitation.call` and ordinary MCP tool calls across
conversations (`"an elicitation-capable call is already active for MCP server \`<server>\`"`
/ `"an ordinary MCP tool call is already in flight for MCP server \`<server>\`"`),
parked elicitations expire after 120 seconds (`"unknown or expired elicitation id \`<id>\`"`),
and dropping the owning conversation's `ElicitationTools` cancels any parked
call and frees the slot (see [MCP lifecycle](mcp.md#one-set-of-servers-per-host)).

---

## Configuration

**implemented.** Managed `secrets` section in `config.yaml`:

```yaml
secrets:
  default_ttl_secs: 300                   # 1..=86400 (24 h ceiling)
  vaults:
    bitwarden:
      type: bitwarden
      server: https://vault.example.org   # self-hosted Bitwarden or Vaultwarden base URL
      email: me@example.org
      expose_usernames: false             # false | "masked" | true
```

`secrets.default_ttl_secs` must be in `1..=86400` (24 hours); config validation
rejects values outside that range. At runtime, `SecretBroker` clamps both its
configured default TTL (to `1ms..=86400s`) and per-request lease `ttl_secs` (to
`1..=86400`), while the web `ResolveSecretRequest` RPC rejects per-request
`ttl_secs` outside `1..=86400` as an invalid argument.
No vault exists unless configured; `--no-secrets` disables the integration.

# bruh

bruh is an agent harness for coding and personal automation, written in Rust. It
runs in the terminal, in the browser, or as a daemon you attach to, and it keeps
the model's working context small by letting it call tools from TypeScript
instead of one JSON tool call at a time.

## Status

**Pre-release.** bruh is a personal project, published for personal and
educational use. It is not production software: interfaces, configuration and
session formats change without notice, and there are no releases, stability
guarantees or support. Expect rough edges.

<p align="center">
  <img src="docs/images/tui-coding.gif" alt="bruh in the terminal fixing a bug in a Rust crate" width="900">
</p>

## Highlights

- **Script mode.** With `tools.mode: script` the model's tools are called from a
  TypeScript module: Oxc strips the types and QuickJS runs the module
  in-process. Tools, MCP servers, browser actions, background tasks and
  sub-agents are awaited functions, so one module can batch many calls into a
  single provider step, and only what the script returns or logs goes back to
  the model.
- **Firefox automation.** The `browser` tool drives Firefox over WebDriver BiDi.
  The web UI shows it live over WebRTC: you watch the agent work, take control
  with mouse and keyboard, and hand it back.
- **Password manager integration.** Vaults (Bitwarden and Vaultwarden today)
  are listed by metadata only. Scripts and recorded tool calls carry opaque
  handles; the harness releases a value to its target only after you approve
  it, or within an approval lease you granted. Tool output is screened for
  released values before the model sees it, on a best-effort basis.
- **Terminal and web.** A terminal UI with full-screen panels, a plain line mode for pipes, and an
  embedded web UI. The daemon keeps conversations running when a terminal goes
  away; terminals and browsers attach to the same sessions.
- **Crate layout.** The core knows items, providers, tools, events and a session
  store. Providers, tools and interfaces are separate crates.

## Script mode

A model in script mode answers "has Northwind paid the October invoice?" by
writing one module:

```ts
await secrets.unlock({ reason: 'Sign in to the Northwind supplier portal' });
const [login] = (await secrets.list({ query: 'Northwind' })).items;

await browser.navigate('https://portal.northwind.example/');
const page = await browser.readPage();
await browser.formFill({
  [page.ref('email', 'Email')]: login.fields.username,
  [page.ref('password', 'Password')]: login.fields.password,
});
await browser.click(page.ref('button', 'Sign in'), { waitFor: { text: 'Invoices' } });
return await browser.text();
```

`login.fields.password` is a handle, not the password. Before the browser tool
types it, bruh shows you the vault item, the fields and the page's origin,
including whether that origin matches the item's saved host. Once you approve,
bruh types the value itself, and refuses if the page's origin changed in the
meantime; the script and the model see only the handle. The portal address is
illustrative.

<p align="center">
  <img src="docs/images/web-script.png" alt="An expanded script: its TypeScript source, the tool calls it made and its return value" width="900">
</p>

### Benchmark

A head-to-head with Claude Code on six agent tasks is described in
[evals/script-native](evals/script-native/README.md). The recorded results in
[RESULTS.md](evals/script-native/RESULTS.md) come from an earlier, unreleased
build and will be re-run on this release.

## Install

bruh builds with a recent stable Rust toolchain on Linux. The web UI is embedded
in the binary; Node is not needed to build or run it.

```sh
git clone https://github.com/birdayz/bruh
cd bruh
cargo install --locked --path crates/cli
```

Building needs a C compiler for the vendored QuickJS. The browser tool needs
Firefox; dictation, desktop control and the VM sandbox have further
requirements, described in [docs/specs](docs/specs). `just install` builds the same binary into `~/bin` and also installs the
bundled skills (code review, dictation).

bruh's shell and file tools run as the user who started it; vault approval is
not a sandbox. For a first try, use a disposable checkout.

## Build a binary with extra providers

Create a separate Rust binary crate. Point these paths at the same bruh checkout
and pin that checkout to a revision. The application owns the choice of
providers; bruh does not load code from its YAML configuration.

```toml
[dependencies]
bruh-cli = { path = "../bruh/crates/cli" }
bruh-core = { path = "../bruh/crates/core" }
anyhow = "1"
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }

[patch.crates-io]
rquickjs-sys = { path = "../bruh/third_party/rquickjs-sys" }
```

Cargo only applies patches from the workspace root: add that patch to your own
root manifest even though bruh's workspace already declares it. Implement
`bruh_cli::NativePlugin` and link it with `Extensions::default().register_plugin(…)`.
The plugin registers provider kinds through `ProcessPluginHost`; its optional
session hook uses `bruh_core::PluginHost` to install tools and commands. Before
starting any threads, return `unsafe { bruh_cli::run(extensions) }` from `main`:
startup removes inherited credentials before creating its runtime. See
[the offline example](crates/cli/examples/extension/src/main.rs) for a provider
factory, browser sign-in, a named setup action and an instance-bound tool and
command. The [native plugin spec](docs/specs/plugins.md) has the contracts.

Use your executable (including when starting the daemon) and configure its
provider under `providers.<kind>.<name>` in `~/.bruh/config.yaml`. For example,
with the offline example's `providers: {example-echo: {work: {label: hello}}}`,
run `bruh-example-extension --provider example-echo/work --plain -p 'Hello'`.

## Quick start

```sh
export ANTHROPIC_API_KEY=...
bruh                                   # terminal UI in the current directory
bruh -p "why does the refill test fail?"  # one turn, then exit
bruh --prompt-stdin < prompt.txt        # one multiline prompt, not in argv
bruh web                               # browser UI on 127.0.0.1:7777
bruh daemon --web                      # keep sessions running; attach with bruh --attach
```

Providers are configured per instance, as `type/name`:

| Provider type | Models | Authentication |
|---|---|---|
| `anthropic` | Claude | `ANTHROPIC_API_KEY` |
| `gemini` | Gemini | `GEMINI_API_KEY` |
| `google-ai-ultra` | Gemini on a Google AI Ultra plan | Sign in with Google (`bruh providers google-ai-ultra/default login`). Not usable yet: sign-in works, but Google has not yet enabled bruh's client for plan requests |
| `openai-compat` | Any OpenAI-compatible server, including Ollama and vLLM | Optional API key |
| `kimi-code` | Kimi, for coding work as Kimi Code membership intends | Kimi Code Console key |
| `deepseek` | DeepSeek V4 Pro and Flash, with thinking mode | `DEEPSEEK_API_KEY` (pay-per-token) |

Configuration lives in `~/.bruh/config.yaml`; see [docs/specs/config.md](docs/specs/config.md).

```yaml
selection:
  provider: { type: anthropic, name: default }
  model: claude-opus-5-5
  effort: high
tools:
  mode: script
secrets:
  vaults:
    personal:
      type: bitwarden
      server: https://vault.example.com
      email: you@example.com
```

## Web UI

`bruh web` serves a single-page UI from the binary: streamed Markdown, saved
conversations grouped by project, file and image uploads, tool activity with
expandable scripts, model and effort selection, context usage, the live browser
pane and the vault panel. Access is protected by a token stored in
`~/.bruh/web-token`. See [docs/web.md](docs/web.md).

<p align="center">
  <img src="docs/images/web-approval.png" alt="Approving a secret for a login form, with the live browser pane" width="900">
</p>

<p align="center">
  <img src="docs/images/web-portal.png" alt="The agent's answer next to the live view of the page it read" width="900">
</p>

## Further features

- **Sub-agents** with their own models and inboxes, started and awaited from scripts.
- **Background tasks** that outlive a turn and report back when they finish.
- **MCP servers** over stdio and HTTP, callable as `mcp.<server>.tools.<tool>(args)`.
- **Skills** in the common `SKILL.md` format.
- **Compaction** of long sessions, and forks of any conversation.
- **Computers**: run tools on remote machines over SSH or in disposable VMs.
- **Code review**: plan, verify and post reviews to GitHub and GitLab.
- **Dictation** into the terminal and browser prompt through a local speech server, and **desktop** control under Sway or X11 ([desktop](docs/specs/desktop.md)).

## Repository layout

```
crates/core      items, provider and tool traits, events, the agent loop
crates/cli       the bruh binary: arguments, daemon, configuration
crates/tui       the terminal UI
crates/web       the web server and the embedded UI
crates/script    the script tool: Oxc and QuickJS
crates/browser   Firefox over WebDriver BiDi, live view
crates/secrets   vault providers, handles, approval
crates/anthropic, google-ai, openai-compat, kimi-code, deepseek
                 one crate per model provider
docs/specs       behaviour specifications
docs/rfcs        design records
```

## Documentation

- [docs/guide.md](docs/guide.md): command-line usage, daemon, web UI, MCP, review, background tasks, compaction and diagnostics in detail
- [docs/specs](docs/specs): the behaviour of each component
- [docs/rfcs](docs/rfcs): design records
- [docs/web.md](docs/web.md): running the web UI, including remote access

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

On Linux the full suite needs unprivileged user namespaces with `newuidmap`
and subordinate UID ranges; see [Linux test prerequisites](docs/guide.md#linux-test-prerequisites).
Tests that drive a real Firefox, Docker, a VM or a terminal are marked `#[ignore]`; run them with `cargo test -- --ignored` on a machine that has them.

## License

MIT, see [LICENSE](LICENSE). Third-party code and assets keep their own
licenses, listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md); `bruh
licenses` prints them. Using a model provider is subject to that provider's
terms.

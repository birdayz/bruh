<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/wordmark-on-dark.svg">
    <img alt="bruh" src="assets/brand/wordmark-on-light.svg" height="96">
  </picture>
</p>

<p align="center">An agent harness for coding and personal automation. Terminal, browser and daemon in one Rust binary.</p>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <img alt="Status: pre-release" src="https://img.shields.io/badge/status-pre--release-e65d30.svg">
</p>

<p align="center">
  <a href="https://nerden.de/bruh">Documentation</a> · <a href="#install">Install</a> · <a href="#quick-start">Quick start</a> · <a href="#script-mode">Script mode</a> · <a href="docs/guide.md">Guide</a> · <a href="#web-ui">Web UI</a>
</p>

<p align="center">
  <img alt="bruh in the terminal fixing a bug in a Rust crate" src="docs/images/tui-coding.gif" width="860">
</p>

bruh keeps the model's working context small. In script mode the model calls its
tools, MCP servers, Firefox and sub-agents from one TypeScript module instead of
one JSON tool call at a time, and only what the script returns reaches the model.

**Pre-release.** bruh is a personal project, published for personal and
educational use. Interfaces, configuration and session formats change without
notice; there are no releases, stability guarantees or support.

## Install

Linux (x86_64, aarch64) and macOS (Apple silicon and Intel):

```sh
curl -fsSL https://github.com/birdayz/bruh/releases/latest/download/bruh-installer.sh | sh
```

The installer puts `bruh` in `~/.local/bin`, verifies the download against the release's
checksums (and its signature, when `cosign` is installed), and installs the bundled skills
(code review, dictation). `--help` lists the options, including `--uninstall`.
[Verify downloads](docs/releasing.md#verifying-a-download).

| Platform | Command |
|---|---|
| Arch Linux ([AUR](https://aur.archlinux.org/packages/bruh-bin)) | `yay -S bruh-bin` (or `bruh-git` for main) |
| From source (Rust stable and a C compiler; on Linux also `pkg-config` and OpenSSL's headers, `libssl-dev` or `openssl-devel`) | `cargo install --locked --git https://github.com/birdayz/bruh bruh-cli` |

Run `bruh --version` to check the installed version. The web UI is embedded in the binary.
The browser tool needs Firefox; dictation, desktop control and the VM sandbox have further
requirements, described in [docs/specs](docs/specs). On macOS, desktop control, terminal
dictation (the browser UI's works), `bruh service`, workspace mounts of computers and the VM
sandbox host are Linux-only for now ([#29](https://github.com/birdayz/bruh/issues/29); the
full list is in [docs/specs/platforms.md](docs/specs/platforms.md)).

bruh's shell and file tools run as the user who started it; vault approval is not
a sandbox. For a first try, use a disposable checkout.

## Quick start

Run `bruh` in a terminal. If nothing is set up yet, choose a provider and follow
the prompts. Use `:setup` to change it later, or `bruh --setup` if a conversation
cannot start. For unattended runs, set up the
provider first or supply its environment variable (for example `ANTHROPIC_API_KEY`).

```sh
bruh                                      # Terminal UI in the current directory
bruh -p "why does the refill test fail?"  # One turn, then exit
bruh --prompt-stdin < prompt.txt          # One multiline prompt, not in argv
bruh web                                  # Browser UI on 127.0.0.1:7777
bruh daemon --web                         # Keep sessions running; attach with bruh --attach
```

### Providers

Providers are configured per instance, as `type/name`:

| Provider type | Models | Authentication |
|---|---|---|
| `anthropic` | Claude | `ANTHROPIC_API_KEY` |
| `gemini` | Gemini | `GEMINI_API_KEY` |
| `codex` | OpenAI's GPT models on a ChatGPT plan, through the Codex backend | Sign in with ChatGPT (`bruh providers codex/default login`), or the Codex CLI's existing `~/.codex/auth.json` |
| `claude-code-sdk` | Claude through the installed Claude Code and its Agent SDK (Linux) | Claude Code's own login (`claude auth login`). Run `bruh providers claude-code-sdk/default setup` once; it downloads the SDK with npm |
| `google-ai-ultra` | Gemini on a Google AI Ultra plan | Sign in with Google (`bruh providers google-ai-ultra/default login`). Not usable yet: sign-in works, but Google has not yet enabled bruh's client for plan requests |
| `openai-compat` | Any OpenAI-compatible server, including Ollama and vLLM | Optional API key |
| `kimi-code` | Kimi, for coding work as Kimi Code membership intends | Kimi Code Console key |
| `deepseek` | DeepSeek V4 Pro and Flash, with thinking mode | `DEEPSEEK_API_KEY` (pay-per-token) |

### Configuration

Configuration lives in `~/.bruh/config.yaml`. Start with the
[minimal config](docs/examples/config/minimal.yaml), or copy sections from the
[configuration examples](docs/examples/config/) and the
[annotated reference](docs/examples/config/reference.yaml). The
[guide](docs/guide.md#configuration) explains when changes take effect.

## Script mode

Script mode is the default: the model gets one tool, `script`, and everything else
(files, shell, tasks, browser, MCP servers) is a function inside it. Oxc strips the
types of the model's TypeScript and QuickJS runs it in-process. Tools are awaited functions, so one module batches many
calls into a single provider step. Asked "has Northwind paid the October invoice?",
the model writes:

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
including whether that origin matches the item's saved host. Once you approve, bruh
types the value itself, and refuses if the page's origin changed in the meantime;
the script and the model see only the handle. The portal address is illustrative.

<p align="center">
  <img alt="An expanded script: its TypeScript source, the tool calls it made and its return value" src="docs/images/web-script.png" width="860">
</p>

A head-to-head with Claude Code on six agent tasks is described in
[evals/script-native](evals/script-native/README.md). The recorded results in
[RESULTS.md](evals/script-native/RESULTS.md) come from an earlier, unreleased build
and will be re-run on this release.

## Web UI

Run `bruh web` for a single-page UI served from the binary: streamed Markdown,
conversations grouped by project, file and image uploads, expandable scripts, model
and effort selection, context usage, the vault panel and a live view of the agent's
Firefox. Watch it work, take over with mouse and keyboard, and hand it back.
Access is protected by a token in `~/.bruh/web-token`. [Web UI guide](docs/web.md)

<p align="center">
  <img alt="Approving a secret for a login form, with the live browser pane" src="docs/images/web-approval.png" width="860">
</p>

The daemon keeps conversations running when a terminal goes away; terminals and
browsers attach to the same sessions.

## Features

- **Firefox** over WebDriver BiDi, shown live in the web UI over WebRTC.
- **Password managers** (Bitwarden and Vaultwarden): vaults are listed by metadata only, values are released to a target after your approval, and tool output is screened for released values on a best-effort basis.
- **Sub-agents** with their own models and inboxes, and **background tasks** that report back when they finish.
- **MCP servers** over stdio and HTTP, callable as `mcp.<server>.tools.<tool>(args)`, and **skills** in the common `SKILL.md` format.
- **Compaction** of long sessions, and forks of any conversation.
- **Computers**: tools on remote machines over SSH or in disposable VMs.
- **Code review**: plan, verify and post reviews to GitHub and GitLab.
- **Dictation** into the terminal and browser prompt, and **desktop** control under Sway or X11.

## Extend

Providers, tools and interfaces are separate crates around a small core. To add a
provider of your own, link it into your own binary as a native plugin; bruh does not
load code from its configuration. [Build a binary with extra providers](docs/guide.md#native-plugins)

## Documentation

- [Guide](docs/guide.md) · [Web UI](docs/web.md) · [Docker compute](docs/compute.md) · [Code review](docs/guide.md#code-review) · [MCP servers](docs/guide.md#mcp-servers)
- [Specifications](docs/specs) · [Design records](docs/rfcs) · [Repository layout](docs/guide.md) · [Development](docs/guide.md#tests)

---

[MIT](LICENSE) · Third-party code and assets keep their own licenses, listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and printed by `bruh licenses`. Using a model provider is subject to that provider's terms.

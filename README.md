<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/wordmark-on-dark.svg">
    <img alt="bruh" src="assets/brand/wordmark-on-light.svg" height="96">
  </picture>
</p>

<p align="center">An agent harness for coding and personal automation. Terminal, browser and daemon in one Rust binary.</p>

<p align="center">
  <a href="https://github.com/birdayz/bruh/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/birdayz/bruh/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
</p>

<p align="center">
  <a href="https://nerden.de/bruh">Documentation</a> · <a href="#install">Install</a> · <a href="#quick-start">Quick start</a> · <a href="#script-mode">Script mode</a> · <a href="#web-ui">Web UI</a> · <a href="docs/guide.md">Guide</a>
</p>

<p align="center">
  <img alt="Terminal recording: bruh finds a failing test in a Rust crate, fixes the bug and runs the tests again" src="docs/images/tui-coding.gif" width="860">
</p>

bruh gives the model one tool: a TypeScript runtime. Files, shell, Firefox, MCP servers and sub-agents
are functions in it, so one script can do the work of many separate tool calls.

## Install

### Linux and macOS

```sh
curl -fsSL https://github.com/birdayz/bruh/releases/latest/download/bruh-installer.sh | sh
```

This installs `bruh` to `~/.local/bin` and its skills to `~/.bruh/skills`. Linux and macOS are supported on
x86_64 and ARM64. [Verify downloads](docs/releasing.md#verifying-a-download) · [What works on macOS](docs/specs/platforms.md#features-by-platform)

### Package managers

| Platform | Command |
| --- | --- |
| Arch Linux ([AUR](https://aur.archlinux.org/packages/bruh-bin)) | `yay -S bruh-bin` |

Run `bruh --version` to check the installed version.

### From source

You need stable [Rust](https://rustup.rs/) and a C compiler, and on Linux also `pkg-config` and OpenSSL's headers
(`libssl-dev` or `openssl-devel`):

```sh
cargo install --locked --git https://github.com/birdayz/bruh bruh-cli
```

## Quick start

Start bruh in a project:

```sh
bruh
```

If nothing is set up yet, bruh lists the providers and helps you enter a key or sign in. Type `:setup` to
change the provider later, or run `bruh --setup` if a conversation cannot start.

**bruh runs commands and edits files as your user, without asking first.** Try it in a checkout you can
afford to lose.

Other ways to start it:

```sh
bruh -p "why does the refill test fail?"  # Answer one prompt and exit
bruh --prompt-stdin < prompt.txt          # Read a long prompt from a file
bruh web                                  # Open the web UI on 127.0.0.1:7777
bruh review                               # Review the branch's pull request or your local changes
```

`-p`, `--prompt-stdin` and `bruh review` never ask for setup. Set up a provider first, or set its environment
variable.

### Providers

Setup stores a key in `~/.bruh/credentials.json`, readable only by you. To avoid storing one, set the environment
variable instead. Choose a provider for one run with `--provider type/name`, or press `Ctrl-P` in the terminal.

| Type | Models | Credentials |
| --- | --- | --- |
| `anthropic` (default) | Claude | `ANTHROPIC_API_KEY` |
| `gemini` | Gemini | `GEMINI_API_KEY` |
| `codex` | OpenAI's GPT models, with a ChatGPT plan | `bruh providers codex/default login`, or an existing Codex CLI login |
| `claude-code-sdk` | Claude, through an installed Claude Code (Linux) | Claude Code's own login, after `bruh providers claude-code-sdk/default setup` |
| `deepseek` | DeepSeek | `DEEPSEEK_API_KEY` |
| `kimi-code` | Kimi, with a Kimi Code membership | `KIMI_CODE_API_KEY` |
| `openai-compat` | Any OpenAI-compatible server | `OPENAI_BASE_URL` and, if needed, `OPENAI_API_KEY` |

`codex` and `claude-code-sdk` use the login of the vendor's own client. Check that your plan's terms allow it.
Setup details are in the [guide](docs/guide.md#auth).

`openai-compat` connects to [Ollama](https://ollama.com/) on this machine unless you set a URL. With a model
you have already pulled, no key is needed:

```sh
bruh --provider openai-compat/default -m qwen3.8:27b
```

### Configuration

Settings live in `~/.bruh/config.yaml`. Start from the [minimal config](docs/examples/config/minimal.yaml) and
copy what you need from the [annotated reference](docs/examples/config/reference.yaml).

## Terminal UI

Run `bruh` and type a request. You can keep typing while it works: `Enter` queues the next message and `Esc`
stops the current turn.

<p align="center">
  <img alt="bruh in the terminal: a conversation beside the session panel, where the agent ticks off its steps" src="docs/images/tui-panel.png" width="860">
</p>

| Key | Action |
| --- | --- |
| `Ctrl-P` | Change the provider, model or effort |
| `Ctrl-S` | Open another session |
| `Ctrl-F` | Fork this session |
| `Ctrl-G` | Show the session panel, where the agent tracks its progress if you ask it to |
| `Ctrl-T` | Show sub-agents and open their conversations |
| `Tab`, then `/` | Find text in the conversation |
| `F1` | Show all keys |

bruh uses the full screen. For your terminal's own scrollback, run `bruh --inline` or set
[`tui.renderer: inline`](docs/specs/config.md#terminal-renderer) in the config.

## Script mode

The model writes TypeScript, and bruh runs it. Only what a script returns, logs or shows as an image goes back
to the model, so large intermediate results stay out of its context.

Asked "Has Northwind paid the October invoice?", it can sign in to a supplier portal and read the page in
one step:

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

`login.fields.password` is a handle, not the password. bruh shows you the vault item and the page that asks
for it. If you approve, bruh fills in the value itself; the script and the model only get the handle.

<p align="center">
  <img alt="The web UI asks to approve a login for the page open in the live browser pane" src="docs/images/web-approval.png" width="860">
</p>

This needs Firefox and a self-hosted Bitwarden or Vaultwarden server; Bitwarden's own cloud is not supported.
[Set up a vault](docs/specs/secrets.md#configuration) · [Scripting reference](docs/specs/scripting.md)

## Web UI

Run `bruh web`, open <http://127.0.0.1:7777> and enter the access key from `~/.bruh/web-token`. Your terminal
sessions are there too. You can attach files, follow sub-agents and background tasks, and watch the agent's
Firefox live. Take control of the browser at any time, then hand it back.

<p align="center">
  <img alt="A conversation in the web UI with its agents, tasks and progress in the side panel" src="docs/images/web-session.png" width="860">
</p>

If nothing is set up yet, the home page opens with provider setup. Change the provider later under **Providers → Set up**.

While `bruh web` runs, `bruh` in a terminal connects to it. Closing the terminal or the browser tab does not
stop the work. On Linux, `bruh service install` keeps it running in the background.
[Web UI guide](docs/web.md) · [Access over Tailscale](docs/web.md#windows-over-tailscale)

## More tools

- **[MCP servers](docs/guide.md#mcp-servers)** over stdio or HTTP, called from scripts as `mcp.<server>.<tool>(args)`.
- **[Skills](docs/guide.md#configuration)** in the `SKILL.md` format, including the ones in `~/.claude/skills`.
- **[Sub-agents](docs/specs/agents.md)**, each with its own model and context.
- **[Code review](docs/guide.md#code-review)** of local changes, GitHub pull requests and GitLab merge requests.
- **[Schedules](docs/specs/project-schedules.md)** for reminders and recurring jobs, run by `bruh web` or `bruh daemon`.
- **[Remote computers](docs/guide.md#computers-experimental)** over SSH, in Docker or in microVMs (experimental).
- **[Android phones](docs/specs/phone.md)** over adb, and **[desktop control](docs/specs/desktop.md)** on Linux with Sway or X11.
- **[Dictation](docs/specs/speech.md)** into the prompt, with your own Whisper server.

## Documentation

- [Guide](docs/guide.md) · [Web UI](docs/web.md) · [Configuration examples](docs/examples/config) · [Docker compute](docs/compute.md)
- [Specifications](docs/specs) · [Design proposals](docs/rfcs) · [Lean proofs](proofs/README.md) · [Changelog](CHANGELOG.md)
- [Add a provider or tool in Rust](docs/guide.md#native-plugins) · [Run the tests](docs/guide.md#tests)

bruh is a personal project. Configuration and session formats can change between versions.

---

[MIT](LICENSE) · [Third-party notices](THIRD_PARTY_NOTICES.md) · Your model provider's terms apply to its use.

# Changelog

All notable changes to bruh. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and versions follow [Semantic Versioning](https://semver.org/). Release process: [docs/releasing.md](docs/releasing.md).

## [Unreleased]

## [0.1.0] - 2027-01-02

Run `bruh` in a project to start a terminal session, or `bruh web` to use the browser.
Both walk you through choosing a provider on first use. Try a disposable checkout first:
bruh runs commands and edits files as your user without asking.

- Choose a provider with an API key, use an OpenAI-compatible server such as Ollama,
  or sign in with a coding subscription. To change providers, use `:setup` in the
  terminal or **Set up** on the web home page.
- `codex` uses a ChatGPT plan through `bruh providers codex/default login` or the
  Codex CLI's `~/.codex/auth.json`. On Linux, `claude-code-sdk` uses Claude Code's
  own login. `bruh providers claude-code-sdk/default setup` installs the pinned SDK.
- The full-screen terminal shows the active model and reasoning effort at startup.
  Failed tool calls stay marked in the transcript, including in scrollback.
- The agent can use files, the shell, Firefox, MCP servers and sub-agents together
  in one TypeScript script. `bruh session atif <journal>` exports a session and its
  sub-agents as one ATIF trajectory for Harbor.
- Prebuilt binaries are available for Linux (static x86_64 and ARM64) and macOS
  (universal, macOS 12 or later). The installer checks archive checksums and, with
  `cosign`, the signature. Release binaries show the commit in `bruh --version`.
- Arch Linux packages: `bruh-bin` for the release binary and `bruh-git` to build
  from source. Building from source on Linux needs `pkg-config` and OpenSSL headers.
- Desktop control, terminal dictation, `bruh service` and the VM sandbox host are
  Linux-only. See [platform support](https://github.com/birdayz/bruh/blob/v0.1.0/docs/specs/platforms.md#features-by-platform)
  for the full list of differences.

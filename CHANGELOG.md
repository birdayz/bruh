# Changelog

All notable changes to bruh. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and versions follow [Semantic Versioning](https://semver.org/). Release process: [docs/releasing.md](docs/releasing.md).

## [Unreleased]

- The `claude-code-sdk` provider (Linux): Claude through the installed Claude Code and the
  Claude Agent SDK, with Claude Code's own login. `bruh providers claude-code-sdk/default setup`
  installs the pinned SDK.
- The `codex` provider: GPT models on a ChatGPT plan through the Codex backend, with ChatGPT
  sign-in (`bruh providers codex/default login`) or the Codex CLI's `~/.codex/auth.json`.
  Building from source on Linux now also needs `pkg-config` and OpenSSL's headers.

## [0.1.0] - unreleased

The first tagged release.

- Prebuilt binaries for Linux (x86_64, aarch64; static) and macOS (universal), an install script
  that verifies checksums and signatures, and the AUR packages `bruh-bin` and `bruh-git`.
- `bruh --version`.
- `bruh session atif <journal>`: a session journal, and the agents it created, as one ATIF
  trajectory (Harbor's format), for benchmark harnesses.
- On macOS, desktop control, terminal dictation, `bruh service` and the VM sandbox host are
  not available yet (#29).

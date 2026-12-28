---
name: bruh-speech
description: Dictation (speech to text into bruh's prompt, terminal and web UI) — diagnose why it does not work, check the speech server, and set one up (whisper.cpp's whisper-server on a GPU host, systemd unit, model, speech.server in ~/.bruh/config.yaml, keys, forwarding through bruh web). Use when the human says dictation, the microphone, speech recognition, Whisper or "speech to text" is broken, slow, inaccurate, or not set up.
---

# Dictation

bruh never runs a speech model itself. Every bruh (`bruh`, `bruh daemon`, `bruh web`)
sends audio to **one speech server** speaking OpenAI's `/v1/audio/transcriptions`,
configured as `speech.server` in `~/.bruh/config.yaml`. Usually that is whisper.cpp's
`whisper-server` on a GPU host, either directly or through that host's `bruh web`,
which forwards to its own server and takes a Bearer key.

Who records:
- **Browser**: the page records (needs HTTPS or localhost) and streams to its `bruh web`.
- **Plain `bruh`** records with `pw-record` and recognises through its own config.
- **`bruh --attach`** records with `pw-record` and streams to the daemon; the daemon's
  config decides the server.

Design: `docs/specs/speech.md` in the bruh repository.

## Look first

```ts
return await speech.status({});   // inside script
```

or `bruh speech status` in a shell (exit 1 when the live check fails). It reports
`configured`, `server_url`, where the key comes from and whether it was found, a live
`check` (a short silent clip transcribed: `ok`, `ms`, `error`), `recent` dictations
with the last error, the config path, and whether `pw-record` exists on this host.
Inside the daemon or `bruh web`, status is that process's: the one the human
dictates through.

The server's own view: `journalctl --user -u bruh-web | grep speech:` (or the daemon's
journal) has one line per dictation: how it ended, when audio and text first came, the
audio's level (peak, median RMS, blocks above -50 dBFS), and what the page reported
(audio context state, browser build, user agent).

## What the facts mean

| Seen | Cause | Fix |
|---|---|---|
| `configured: false` | no `speech.server` | configure one (below) |
| check error "connection refused" | server not running | start it (`systemctl --user status whisper-server`) |
| check error 401 | wrong or missing key | the key must be the target bruh web's access token (`~/.bruh/web-token` there), in the file `api_key_file` names |
| check error 508 | bruh hosts forward to each other | one host must point at a real whisper-server |
| check ok, slow (> 1 s) | server on a CPU or weak GPU | point at a GPU host's server |
| log: no audio, page says context `suspended` | the browser did not start Web Audio | phone (Firefox for Android): tap the pulsing "Tap to start"; desktop: see the next row |
| desktop browser fails, a fresh browser works | the host's audio service is stuck | `journalctl --user -u pipewire-pulse`; `systemctl --user restart pipewire pipewire-pulse wireplumber` |
| audio arrives, median below -70 dBFS | microphone delivers near silence | wrong source (`speech.capture.terminal.source`, `pactl list short sources`), muted, or Android's microphone access toggle |
| mic button greyed with a reason | page on plain http | open the HTTPS address |
| text wrong on names | vocabulary | add the names to `speech.prompt`; avoid long generic lists, they hurt other words |

Check facts before changing anything, change one thing, then run status again.

## Configure a client

```yaml
speech:
  server:
    url: http://127.0.0.1:8178/v1/audio/transcriptions          # whisper-server on this host
    # or another host's bruh web, which forwards to its own server:
    # url: https://workstation.example.ts.net/v1/audio/transcriptions
    # api_key_file: ~/.bruh/speech-key   # that host's ~/.bruh/web-token, mode 0600
  languages: [de, en]   # candidates the language is detected among
  capture:
    terminal:
      source: ""        # PipeWire source for terminals; empty = default
```

The section is read when each dictation starts: no restart. A key belongs in a file or
an environment variable (`api_key_env`), never in the config.

## Set up whisper-server on a GPU host

```sh
git clone https://github.com/ggml-org/whisper.cpp ~/.local/opt/whisper.cpp
cd ~/.local/opt/whisper.cpp && git checkout "$(git tag -l 'v*' --sort=-v:refname | head -1)"
cmake -B build -DGGML_VULKAN=ON -DCMAKE_BUILD_TYPE=Release   # or -DGGML_CUDA=ON on NVIDIA
cmake --build build -j --target whisper-server
mkdir -p ~/.bruh/models && curl -L -o ~/.bruh/models/ggml-large-v3-turbo.bin \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin
```

Vulkan needs cmake, glslc (shaderc), the Vulkan headers and SPIRV-Headers (if
`spirv/unified1/spirv.hpp` is missing, install spirv-headers or build them into a prefix
and pass `-DCMAKE_PREFIX_PATH` plus `CXXFLAGS=-I<prefix>/include`). Without a GPU it
works on the CPU, far too slowly for live text.

`~/.config/systemd/user/whisper-server.service`:

```ini
[Unit]
Description=whisper.cpp speech server for bruh dictation

[Service]
ExecStart=%h/.local/opt/whisper.cpp/build/bin/whisper-server \
  -m %h/.bruh/models/ggml-large-v3-turbo.bin --host 127.0.0.1 --port 8178 \
  --inference-path /v1/audio/transcriptions -l auto -sns -nlp
Restart=always

[Install]
WantedBy=default.target
```

`systemctl --user daemon-reload && systemctl --user enable --now whisper-server`, then
`speech.server.url: http://127.0.0.1:8178/v1/audio/transcriptions` and
`bruh speech status`. `-l auto` lets it detect the language (bruh restricts detection
to `speech.languages` itself), `--host 127.0.0.1` keeps it private: other machines go
through this host's `bruh web`, which checks a key.

On a machine whose setup is recorded somewhere (a setup repository, a journal),
record what you installed and configured there too.

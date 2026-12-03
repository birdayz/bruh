# bruh-speech

Dictation for bruh's frontends: 16 kHz PCM in, live text out
(`docs/specs/speech.md`). Recognition is a speech server's, through OpenAI's
`/v1/audio/transcriptions` (`src/remote.rs`): normally whisper.cpp's
`whisper-server` on a GPU host. This crate runs no model and links no
whisper.cpp; the last commit that did is tagged `speech-embedded-whisper`.

Setting up a server, configuring a client and diagnosing failures: the bundled
`bruh-speech` skill (`skills/bruh-speech/SKILL.md`).

## Measurements (whisper-server v1.9.5, a 24 GB consumer GPU, Vulkan)

large-v3-turbo: a pass over up to 20 s of phrase takes 150–250 ms. On a
12-core desktop CPU alone the same pass takes 24 s (the encoder always runs a padded
30 s window): a CPU is fine for final text only.

## Evaluation

`evals/speech` streams synthesised dictations through a real engine and a
real server and scores them; see its README.

# Dictation evaluation

Streams synthesised dictations through bruh's real dictation engine
(`crates/speech`, Whisper large-v3-turbo on the GPU), as a microphone would,
and scores what the human would have seen (`docs/specs/speech.md`).

```sh
uv run evals/speech/run.py synth                    # clips into .cache/ (Piper, offline after one voice download)
uv run evals/speech/run.py eval --label mine        # ~12 min: real time, one clip after another
uv run evals/speech/run.py eval --tuning '{"step_ms": 300}' --label step300
uv run evals/speech/run.py eval --prompt "cargo, clippy" --label vocab
uv run evals/speech/run.py eval --only 'mix-|long-' --label subset
uv run evals/speech/run.py compare mine step300
```

`eval` needs a speech server: `--server URL` (default
`http://127.0.0.1:8178/v1/audio/transcriptions`, whisper-server; a key in
`SPEECH_KEY`). It builds `crates/speech/examples/eval.rs` and runs it. The example feeds
each clip in 100 ms chunks at real-time speed, records every update and every
Whisper call (audio length, language, prompt, output), then sends the whole clip once to the same server for comparison. Results land in
`results/<label>.json`; raw timelines in `.cache/raw-<label>.jsonl`.

## In a browser

`browser.py` checks the web UI end to end the way a phone uses it: Playwright
with a phone profile, one real tap on the microphone after focusing the box,
the browser's own fake microphone, CPU slowed 4×. It records when the tap showed (outlined, "starting"),
when the button turned red (the first audio left the page), when the AudioContext ran, the text over time, main-thread stalls
(long tasks) and errors shown, and fails on a tap that does not start, audio
that never runs, no text, wrong text or stalls over 200 ms.

```sh
cargo build --release                                     # the binary it serves
uv run evals/speech/browser.py                            # Chromium, Pixel 7, two clips
uv run evals/speech/browser.py --script-click             # started by a script, not a tap
uv run evals/speech/browser.py --conversation ~/.bruh/sessions/<long>.jsonl   # a copy, in a long transcript
uv run evals/speech/browser.py --browser firefox --device "Desktop Firefox"
docker run -d --name pw-server --network host --init mcr.microsoft.com/playwright:v1.65.0-noble \
  npx -y playwright@1.65.0 run-server --port 3010 --host 127.0.0.1
uv run evals/speech/browser.py --connect ws://127.0.0.1:3010/ --browser webkit --device "iPhone 15"
```

Only Chromium can play a clip as its microphone; WebKit and Firefox hear a test
tone, so for them only starting, audio and errors are checked. WebKit needs
Ubuntu libraries, hence its Docker image. The server runs from a temporary
home: `--conversation` copies the journal, the real sessions are not touched.

What it cannot show: a phone's soft keyboard, iOS's own autoplay enforcement
(Playwright's WebKit lets a context created outside a tap run anyway, though it
does start it `suspended` where Chromium starts it `running`), and the
phone's network. A fake microphone built from another AudioContext is not a
substitute: in a profile that disallows autoplay it plays nothing at all.

## Corpus

`corpus.py`: German, English and mixed instructions to a coding agent, short
("Stop.", "Ja, mach das."), long (25 s paragraphs) and multi-phrase ones with
pauses, read by local Piper voices (German and British English, see
the comments in `corpus.py` for each voice's dataset license), English read by
German voices, and fillers ("ähm"). Some are also heard noisy
(15 dB SNR), fast (+20 %) and quiet (−18 dB). Two clips have no speech at all.
Clips prefixed `ho-` are held out: jargon that no vocabulary prompt tried here
contains.

`synth` runs [Piper](https://github.com/OHF-Voice/piper1-gpl) locally through
`uv`; the first run downloads the voices from
[rhasspy/piper-voices](https://huggingface.co/rhasspy/piper-voices) into
`.cache/voices`, after which synthesis needs no network. Piper's voices carry no
word alignments, so word timings are estimated by spreading each phrase's voiced
span over its words by length; the lag metrics are accurate to a fraction of a
word. To evaluate recorded speech instead, put 16 kHz mono WAV files and their
`<id>.json` (`reference` text and `words` as `[start, end, word]` seconds) in
`.cache/` and list them in `.cache/manifest.json`.

Synthetic speech is cleaner than a person at a desk: no breathing, no
hesitation inside words, no room. It is good at catching streaming mistakes,
which is what this measures; a real microphone will be worse in absolute terms.

## Metrics

- **wer**: word error rate of the final text against the script, after
  lowercasing and removing punctuation; **offline_wer** the same for one pass
  over the whole clip. Their difference is what streaming costs.
- **heldout_wer**, **heldout_offline_wer**: the same over `ho-` clips.
- **hallucinated_words**: words produced by the clips without speech.
- **first_text_ms**: from the first spoken word's start to the first text.
- **word_lag_ms** (median, p90 per clip): from a word's end in the audio to the
  first update showing that many words.
- **commit_lag_ms**: the same for settled words.
- **final_ms**: from stopping to the final text.
- **revisions_per_clip**, **revised_words**: updates that took back displayed
  words, and how many.

## Runs

Each row changed one thing; 43 clips until `r2-`, 54 after. These runs used an
earlier synthesised corpus with different voices, so absolute numbers from the
current Piper clips are not comparable with them; compare runs made on the same
clips.

| label | change | wer | offline | lag ms (p90) | first ms | rev/clip |
|---|---|---|---|---|---|---|
| base | LocalAgreement-2, prompt = all committed text | 32.4 % | 8.3 % | 406 (1735) | 504 | 6.1 |
| align | prompt only finished phrases; quietest-gap cuts; held periods | 13.0 % | 8.3 % | 138 (363) | 504 | 4.8 |
| dp | committed words lined up by edit distance over letters | 11.0 % | 8.3 % | 138 (358) | 504 | 4.5 |
| replace | a phrase's final pass decides its text; final passes detect language | 9.5 % | 8.3 % | 136 (398) | 503 | 5.2 |
| context | prompt keeps the held period; no prompt across a language change | 9.35 % | 8.3 % | 137 (398) | 504 | 5.4 |
| vocab | + a vocabulary of words from the test sentences | 7.3 % | 6.9 % | 116 (360) | 530 | 5.4 |
| r2-none | 54 clips, no vocabulary | 8.7 % (held out 5.9 %) | 7.9 % (6.4 %) | 141 (387) | 509 | 4.9 |
| r2-vocab | generic coding vocabulary | 8.4 % (held out 7.6 %) | 7.9 % (7.6 %) | 106 (332) | 498 | 4.7 |
| r2-minspeech500 | first pass after 500 ms of speech, not 300 | 8.7 % | 7.9 % | 165 (454) | 711 | 4.7 |
| r2-step300 | a live pass every 300 ms, not 400 | 8.7 % | 7.9 % | 109 (316) | 507 | 6.4 |
| fix-turbo | through whisper-server v1.9.5, turbo; live passes lock the language again, segments joined into words | 8.4 % (held out 5.9 %) | 7.6 % | 141 (386) | 502 | 4.9 |
| fix-large-v3 | the same, large-v3 | 7.5 % (held out 4.1 %) | 7.5 % | 228 (492) | 536 | 5.1 |

What they showed:

- **Never prompt a phrase with its own words.** The baseline prompted every pass
  with all committed text, including words still in the phrase's audio;
  Whisper then skipped them or invented continuations. Fixing that alone took
  the error rate from 32 % to 14 % on a subset.
- **Whisper's segment timestamps are too rough to cut audio at.** Cutting long
  phrases there lost and doubled words at every cut; cutting at the quietest
  100 ms (a gap between words) does not.
- **Line words up by letters, not by count.** "WebSocket" / "web socket",
  "Okay" / "Ok" shifted every later word by one when aligned by index.
- **Early live passes guess wrong, so the final pass must be allowed to
  correct them.** The first 0.5 s of speech is often detected as the wrong
  language ("Yeah" for "Ja", "Thank you" in noise). Letting the final pass of a
  phrase replace its live text, and detect the language over the whole phrase,
  removed most of the remaining gap to offline.
- **A generic vocabulary prompt is not free.** It helps the words it lists and
  hurts others: held-out jargon went from 5.9 % to 7.6 %. The default is no
  prompt; `speech.prompt` is for a project's own names.
- **Step and first-pass timing only move latency and flicker.** Final text
  comes from each phrase's final pass, so accuracy is unchanged. A 300 ms step
  is 30 ms faster at the median but revises 29 % more and keeps the GPU busier;
  400 ms stays the default. Waiting for 500 ms of speech delays the first text by
  200 ms for no fewer revisions.
- **Through a server costs nothing in accuracy.** A first server run (10.7 %)
  had a client bug: live passes never fixed the phrase's language. Fixed, turbo
  through whisper-server matches the embedded engine (8.4 % vs 8.7 %).
- **large-v3 over turbo**: 10 % fewer errors, 30 % fewer on held-out jargon, for
  ~90 ms more lag per word (a pass 0.28 s instead of 0.18 s on a 24 GB consumer GPU)
  and 3.1 GB of VRAM instead of 1.6.
- What remains is mostly the model, not streaming: offline makes the same
  mistakes ("Bild" for "Build", "Brunch" for "Branch" from German voices,
  "Force Wizzleys"). Held out, streaming matches or beats one offline pass.

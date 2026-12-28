# Dictation

Speech fills the prompt; it does not hold a conversation. The terminal and the
browser both offer it: a key or a button starts listening, words appear in the
input box at the caret while the human speaks, and nothing is sent until the
human sends it. There is no spoken reply and no voice mode.

## Shape

- `bruh-speech` owns dictation. It is a frontend facility, not core: core
  never hears audio and knows no dictation types.
- bruh runs no speech model. Recognition is a **speech server's**: anything
  speaking OpenAI's `/v1/audio/transcriptions`, normally whisper.cpp's
  `whisper-server` on a GPU host, run by systemd, configured as
  `speech.server`. Without one there is no dictation, and a dictation fails at
  once with that reason. (Until the tag `speech-embedded-whisper` whisper.cpp
  was linked into bruh; it made every build compile whisper.cpp with Vulkan and
  every process that dictated hold the model. `whisper-server` speaks HTTP over
  TCP only, no stdin/stdout or Unix socket, so it is a service, not a child bruh
  starts.)
- Every pass of the live loop is one request: 16 kHz WAV,
  `response_format=verbose_json`. Live passes send `temperature_inc=0` (no
  fallback). A phrase whose language is not fixed yet lets the server detect it
  and sends bruh's own `languages` field with the candidates; a server that
  ignores it and answers in another language is asked again in the first
  candidate. Language names ("german") map to codes with whisper.cpp's table.
  Segments are joined before they are split into words: a server may end a
  segment inside a word.
- `bruh web` serves `POST /v1/audio/transcriptions` by forwarding to its own
  `speech.server`, for a Bearer key equal to its access token (no cookie: a
  browser session cannot be ridden to it). That is how other machines reach a
  GPU host's `whisper-server`, which listens on localhost without a key. A
  request counts the bruh hosts it passed (`x-bruh-speech-hops`); after
  `MAX_HOPS` (3) it is refused with 508, so hosts misconfigured to forward to
  each other do not do so forever.
- One `Engine` per process owns a single worker thread; passes from concurrent
  dictations queue on it. It records recent outcomes (dictations, failures, the
  last error) for status.
- **Status for the agent.** The `speech` tool (`speech.status()` in `script`) and
  `bruh speech status` report the configured server, where its key comes from and
  whether it was found, a live check (a short silent clip transcribed), recent
  outcomes, the config path and this host's `pw-record`. In the daemon and
  `bruh web` the tool reports that process's engine, the one the human
  dictates through. The bundled `bruh-speech` skill says how to read it and how
  to set up a server: diagnosis and setup are the agent's work, not a wizard's.
- Each dictation the server handles leaves one log line: how it ended, when
  audio and text first came, the audio's level (peak, RMS per 100 ms, blocks
  above -50 dBFS) and what the page reported (audio context state, its build,
  the user agent).

## Audio

Every frontend delivers 16 kHz mono signed 16-bit PCM. Resampling happens where
the audio is captured, so the recognizer never decodes a container or codec:

- The terminal runs `pw-record` for the configured `speech.capture.terminal.source` (default:
  PipeWire's default source) with raw output on its stdout.
- The browser captures the microphone with `getUserMedia`, downsamples in an
  `AudioWorklet` and sends the samples over a WebSocket.

A dictation is bounded to ten minutes; audio after that ends it as if the human
had stopped.

## Live text

Whisper is not a streaming model. Live text comes from repeatedly transcribing
the current phrase and agreeing on what stays the same:

1. Audio accumulates in the *phrase*: the audio since the last cut. Silence
   before the first speech is dropped, keeping a short lead-in.
2. An energy voice-activity detector marks 20 ms frames as speech or silence
   against an adaptive noise floor. No pass runs over audio without speech, so
   silence cannot make Whisper invent text; a noise shorter than
   `min_speech` is dropped without a pass.
3. Once the phrase has enough speech, a *live pass* (greedy, no temperature
   fallback) transcribes the whole phrase every `step` of new audio. Words
   that two consecutive passes agree on, as a common prefix after normalising
   case and punctuation, are *settled*; the rest of the newest pass is
   *tentative*. Settled words stay settled while later passes still say them,
   lined up by an edit distance over their letters rather than by position,
   because Whisper may write "WebSocket" once and "web socket" the next time.
4. A pause of `pause` after speech *cuts* the phrase: a *final pass* over the
   phrase up to the middle of the pause decides its text, replacing what the
   live passes said, and the phrase starts again after it. A phrase longer
   than `max_window` is cut the same way at its quietest 100 ms (a gap between
   words), not at Whisper's segment timestamps, which are too imprecise to cut
   audio at; settled words beyond that cut stay settled in the next phrase.
5. Stopping runs a final pass over what remains.

Final passes are careful (temperature fallback allowed) and detect the
phrase's language over the whole phrase. Early live passes often guess wrong,
and words they settle can only be corrected because the final pass is the
phrase's text; the evaluation measured this as the largest single gain after
the prompt rule below.

Each pass is prompted with `speech.prompt` (vocabulary) and the end of the
text of finished phrases, punctuated as it will be. Never with the phrase's own
words: they are still in its audio, and a prompt that says them makes Whisper
skip them. No finished text is given to a phrase whose language differs from the
previous phrase's: German context pulls English words towards German ones.

Whisper ends every phrase cut at a pause with a full stop, also where the
speaker only took a breath. That period is held until the next word: before a
lowercase word it becomes a comma, otherwise it stays.

## Language

German and English, detected, never asked for. `speech.languages` lists the
candidates (default `[de, en]`; empty means any language Whisper knows). Each
phrase detects its own language from Whisper's language probabilities,
restricted to the candidates, and fixes it once the phrase has 1.5 s of speech,
so live text does not flip language mid-sentence; the next phrase may speak the
other one. German sentences keep English technical terms as Whisper writes them.

## Events

A dictation reports `Text { committed, tentative }` after every pass, whole
strings for the whole dictation, then exactly one `Done(text)` or
`Failed(message)`. `committed` is the finished phrases and the current
phrase's settled words; `tentative` the rest. Finished phrases never change
again, except that a held period may become a comma; the current phrase's
settled words may still be corrected by its final pass. Dropping a dictation
cancels it: no final pass, no events.

## Frontends

The frontend owns where the text goes. When dictation starts it records the
caret as the anchor, and every update replaces the dictated range with
`committed + tentative` (a space is put before it when the text before the
anchor does not end in whitespace). Text outside the range is never touched.

**Where dictation is driven.** One engine per process that owns
conversations, each talking to its configured server: plain `bruh` (no daemon) has its own; `bruh daemon` and
`bruh web` have one shared by every browser and every attached terminal. An
attached terminal is a pipe like a browser: it records (`speech.capture.terminal.source` is
read on its side) and streams the PCM to the daemon over the `Dictate` RPC on
the native socket (`DictateRequest` audio / `finish`, `DictateResponse` text,
done, error); the daemon's `speech` section decides the model, languages,
prompt and server, read when each dictation starts. Ending the request stream
without `finish` cancels. The RPC is refused over HTTP: browsers use their
WebSocket. Frontends hold `bruh_speech::Dictate`, never the engine.

**Terminal.** Ctrl-Space starts and stops dictation. While it runs the editor
does not take other edits: Esc and Ctrl-Space stop and keep the text, Enter
stops and sends once the final text is in, Ctrl-C cancels and removes the
dictated range. The status bar shows the elapsed time while listening and
"transcribing" while the final pass runs; tentative text is drawn dim. The
microphone is that of the machine the terminal process runs on.

**Browser.** A microphone button in the composer, or Ctrl-Space in the box,
starts and stops dictation. On the button, a press shorter than 350 ms toggles;
holding it longer is push-to-talk ("Release to send"): the release stops and
sends once the final text is in, and a press the system cancels keeps the text
unsent. The release also resumes audio a phone held back at the press; while it runs the box is read-only. Enter or Send
stops and sends once the final text is in; Escape stops. The AudioContext is created and resumed inside the tap that
starts dictation, before the permission prompt: mobile browsers (iOS Safari
above all) keep a context made after an await suspended, and no audio flows.
That context is kept while it starts, however long: it is never closed or
replaced for being slow. In Firefox a page's contexts and its microphone share
one audio graph, whose audio stream starts when the microphone opens; on a
phone that takes about half a second, and closing a context that is still
starting (an earlier workaround did, after half a second) is what left the
graph without audio for seconds, while every new context joined the same
stuck graph. The
button keeps the box's focus (no blur, so a phone's keyboard does not close and
move the composer under the finger) and does not focus the box on touch
screens. The button shows "starting" (outlined) until the first audio
leaves the page, and red only then. The microphone is opened with echo
cancellation, noise suppression and gain control: without them Firefox on
Android hands over the microphone unamplified, near silence. When no audio
arrives within two seconds of the microphone opening, the page releases the
microphone and the context, which takes their graph with them (the way a
second tap always worked), and opens both again, twice at most; after that the
button asks for a tap, which does the same inside the gesture. On
Firefox for Android every dictation also starts with a throwaway: the first
opening is let go of as soon as the microphone is granted and both are opened
again at once. Its log shows stalls mostly when a dictation starts several
seconds to a minute after the last one ended, rarely right after or after a
long pause, and an opening right after letting go started in about 0.7 s.
This is an experiment, kept only if the log shows fewer stalls; each
dictation reports how long ago the page last let go of a microphone. Every client
event the page reports carries its time since the tap. Stopping a stuck graph
does not wait for its flush. The browser only
allows microphones in a secure context, so this needs HTTPS or localhost: on
plain HTTP over Tailscale the button is disabled with that reason. The socket is
`GET /api/speech`, upgraded to a WebSocket after the ordinary host, origin and
session-cookie checks: binary frames carry PCM upward, a text frame `stop`
ends the dictation, and JSON text frames carry `{type: "text", committed,
tentative}`, `{type: "done", text}` and `{type: "error", message}` back.
Closing the socket cancels.

## Configuration

```yaml
speech:
  languages: [de, en]
  prompt: ""            # vocabulary, e.g. "bruh, cargo, clippy, TUI, GitHub"
  capture:
    terminal:
      source: ""        # PipeWire source for the terminal; empty is the default
  server:
    url: http://127.0.0.1:8178/v1/audio/transcriptions   # whisper-server here
    model: whisper-1    # what the server calls its model
    api_key_file: ~/.bruh/speech-key   # or api_key_env; never the key itself
```

The section is a projection: a dictation reads it when it starts, so a changed
server applies to the next dictation without a restart.

## Evaluation

`evals/speech` synthesises German, English and mixed dictations with
text-to-speech, streams them through a real engine in real time and scores the
final text (word error rate against the script and against one offline pass
over the whole clip), the delay until text appears and until the final text,
and how much displayed text was later revised. Tuning changes are judged there;
its README records the runs that shaped this design.

#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["piper-tts>=1.3", "jiwer>=3.0", "numpy>=2"]
# ///
"""Dictation evaluation: synthesise speech, stream it through bruh's engine, score.

    uv run evals/speech/run.py synth                 # build the clips offline with Piper (cached)
    uv run evals/speech/run.py eval --label base     # stream them, score, save
    uv run evals/speech/run.py eval --tuning '{"step_ms": 300}' --label step300
    uv run evals/speech/run.py compare base step300

Streams in real time (--speed changes that). See README.md for the metrics.
"""

import argparse
import asyncio
import json
import os
import re
import statistics
import subprocess
import sys
import wave
from pathlib import Path

import numpy as np

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CACHE = HERE / ".cache"
RESULTS = HERE / "results"
RATE = 16000

sys.path.insert(0, str(HERE))
import corpus  # noqa: E402


def spoken(text: str) -> str:
    return re.sub(r"[{}]", "", text)


def expected(text: str) -> str:
    return re.sub(r"\{[^}]*\}", "", text)


VOICES = CACHE / "voices"
_loaded = {}


def piper_voice(name: str):
    """A Piper voice from `corpus.VOICES`, downloaded once into the cache."""
    from piper import PiperVoice

    if name not in _loaded:
        model = VOICES / f"{name}.onnx"
        if not model.exists():
            VOICES.mkdir(parents=True, exist_ok=True)
            subprocess.run(
                [sys.executable, "-m", "piper.download_voices", "--download-dir", str(VOICES), name],
                check=True,
            )
        _loaded[name] = PiperVoice.load(str(model))
    return _loaded[name]


def word_times(words: list[str], weights: list[int], start: float, end: float):
    """Word timings spread over the voiced span by each word's length.

    Piper's released voices carry no alignments, so timings are an estimate:
    good to a fraction of a word, which is what the lag metrics need.
    """
    total = sum(weights) or 1
    out, t = [], start
    for word, weight in zip(words, weights):
        span = (end - start) * weight / total
        out.append((t, t + span, word))
        t += span
    return out


async def tts(text: str, voice: str, rate: str):
    """Synthesise one phrase locally: 16 kHz mono float audio and word timings."""
    from piper import SynthesisConfig

    speed = 1 + int(rate.rstrip("%")) / 100
    model = piper_voice(voice)
    chunks = list(model.synthesize(text, SynthesisConfig(length_scale=1 / speed)))
    raw = b"".join(c.audio_int16_bytes for c in chunks)
    pcm = subprocess.run(
        ["ffmpeg", "-loglevel", "error", "-f", "s16le", "-ar", str(chunks[0].sample_rate), "-ac", "1",
         "-i", "pipe:0", "-ar", str(RATE), "-ac", "1", "-f", "s16le", "pipe:1"],
        input=raw, capture_output=True, check=True,
    ).stdout
    audio = np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / 32768.0
    loud = np.flatnonzero(np.abs(audio) > 0.02)
    start, end = (loud[0] / RATE, loud[-1] / RATE) if loud.size else (0.0, len(audio) / RATE)
    words = text.split()
    phonemes = " ".join("".join(c.phonemes) for c in chunks).split()
    weights = [len(p) for p in phonemes] if len(phonemes) == len(words) else [len(w) for w in words]
    return audio, word_times(words, weights, start, end)


def noise(n: int, seed: int) -> np.ndarray:
    """Pink-ish room noise."""
    rng = np.random.default_rng(seed)
    white = rng.standard_normal(n + 64)
    pink = np.convolve(white, np.ones(16) / 16, mode="same")[:n] * 0.7 + white[:n] * 0.3
    return pink / (np.sqrt(np.mean(pink**2)) + 1e-9)


def write_wav(path: Path, audio: np.ndarray):
    pcm = (np.clip(audio, -1, 1) * 32767).astype(np.int16)
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(RATE)
        w.writeframes(pcm.tobytes())


async def synth_clip(cid, voice, phrases, pause, rate, snr, gain, seed):
    lead, trail = 0.6, 1.0
    parts = [np.zeros(int(lead * RATE), np.float32)]
    words = []
    t = lead
    for i, phrase in enumerate(phrases):
        if i:
            parts.append(np.zeros(int(pause * RATE), np.float32))
            t += pause
        audio, ws = await tts(spoken(phrase), voice, rate)
        words += [(t + a, t + b, w) for a, b, w in ws]
        parts.append(audio)
        t += len(audio) / RATE
    parts.append(np.zeros(int(trail * RATE), np.float32))
    audio = np.concatenate(parts)
    speech_rms = np.sqrt(np.mean(np.concatenate([p for p in parts if p.any()]) ** 2)) if audio.any() else 0.05
    if snr is not None:
        audio = audio + noise(len(audio), seed) * speech_rms / (10 ** (snr / 20))
    audio = audio * (10 ** (gain / 20))
    return audio, words


async def synth(_args):
    CACHE.mkdir(exist_ok=True)
    manifest = []
    conditions = {c[0]: c for c in corpus.CONDITIONS}
    jobs = []
    for sid, voices, phrases, pause in corpus.SCRIPTS:
        for v, voice in enumerate(voices):
            names = ["clean"] + (corpus.EXTRA.get(sid, []) if v == 0 else [])
            for name in names:
                jobs.append((f"{sid}.{voice}.{name}", voice, phrases, pause, conditions[name]))
    for i, (cid, voice, phrases, pause, (_, rate, snr, gain)) in enumerate(jobs):
        wav = CACHE / f"{cid}.wav"
        meta = CACHE / f"{cid}.json"
        if not (wav.exists() and meta.exists()):
            audio, words = await synth_clip(cid, voice, phrases, pause, rate, snr, gain, seed=i)
            write_wav(wav, audio)
            meta.write_text(json.dumps({"reference": " ".join(expected(p) for p in phrases), "words": words}))
            print(f"synth {cid}", file=sys.stderr)
        manifest.append({"id": cid, "wav": str(wav)})
    for sid, seconds, snr in corpus.SILENCE:
        wav = CACHE / f"{sid}.wav"
        meta = CACHE / f"{sid}.json"
        audio = np.zeros(int(seconds * RATE), np.float32)
        if snr is not None:
            audio = noise(len(audio), 7) * 0.05 / (10 ** (snr / 20))
        write_wav(wav, audio)
        meta.write_text(json.dumps({"reference": "", "words": []}))
        manifest.append({"id": sid, "wav": str(wav)})
    (CACHE / "manifest.json").write_text(json.dumps(manifest, indent=1))
    print(f"{len(manifest)} clips", file=sys.stderr)


def norm_words(text: str) -> list[str]:
    text = text.lower().replace("-", " ").replace("/", " ")
    text = re.sub(r"[^\w\s']", " ", text)
    return text.split()


def lcp(a, b):
    n = 0
    for x, y in zip(a, b):
        if x != y:
            break
        n += 1
    return n


def score_clip(r, meta):
    import jiwer

    ref = norm_words(meta["reference"])
    hyp = norm_words(r["final"])
    off = norm_words(r["offline"])
    out = {"id": r["id"], "ref_words": len(ref), "error": r.get("error")}

    def errors(h):
        if not ref:
            return len(h), 0
        o = jiwer.process_words(" ".join(ref), " ".join(h) if h else "")
        return o.substitutions + o.deletions + o.insertions, len(ref)

    out["errors"], _ = errors(hyp)
    out["offline_errors"], _ = errors(off)
    words = meta["words"]
    timeline = r["timeline"]
    onset = words[0][0] * 1000 if words else None
    shown = [(e["t_ms"], norm_words((e["committed"] + " " + e["tentative"]).strip()), norm_words(e["committed"])) for e in timeline]
    if onset is not None:
        first = next((t for t, s, _ in shown if s), None)
        out["first_text_ms"] = None if first is None else first - onset
        lags, commit_lags = [], []
        for i, (_, end, _) in enumerate(words[: len(ref)]):
            end_ms = end * 1000
            t_show = next((t for t, s, _ in shown if len(s) > i), r["done_ms"])
            t_commit = next((t for t, _, c in shown if len(c) > i), r["done_ms"])
            lags.append(t_show - end_ms)
            commit_lags.append(t_commit - end_ms)
        out["word_lag_ms"] = statistics.median(lags) if lags else None
        out["word_lag_p90_ms"] = sorted(lags)[int(len(lags) * 0.9)] if lags else None
        out["commit_lag_ms"] = statistics.median(commit_lags) if commit_lags else None
    out["final_ms"] = r["done_ms"] - (r["finish_ms"] or r["done_ms"])
    revisions = 0
    revised_words = 0
    prev = []
    for _, s, _ in shown:
        keep = lcp(prev, s)
        if keep < len(prev):
            revisions += 1
            revised_words += len(prev) - keep
        prev = s
    out["revisions"] = revisions
    out["revised_words"] = revised_words
    out["updates"] = len(shown)
    out["final"] = r["final"]
    out["offline"] = r["offline"]
    out["reference"] = meta["reference"]
    return out


def summarize(scored):
    ref = sum(s["ref_words"] for s in scored)
    held = [s for s in scored if s["id"].startswith("ho-")]
    held_ref = sum(s["ref_words"] for s in held) or 1
    def mean(key):
        v = [s[key] for s in scored if s.get(key) is not None]
        return round(statistics.mean(v)) if v else None
    def med(key):
        v = [s[key] for s in scored if s.get(key) is not None]
        return round(statistics.median(v)) if v else None
    return {
        "clips": len(scored),
        "wer": round(sum(s["errors"] for s in scored if s["ref_words"]) / ref, 4),
        "offline_wer": round(sum(s["offline_errors"] for s in scored if s["ref_words"]) / ref, 4),
        "heldout_wer": round(sum(s["errors"] for s in held) / held_ref, 4),
        "heldout_offline_wer": round(sum(s["offline_errors"] for s in held) / held_ref, 4),
        "hallucinated_words": sum(s["errors"] for s in scored if not s["ref_words"]),
        "first_text_ms": mean("first_text_ms"),
        "word_lag_ms": med("word_lag_ms"),
        "word_lag_p90_ms": med("word_lag_p90_ms"),
        "commit_lag_ms": med("commit_lag_ms"),
        "final_ms": mean("final_ms"),
        "revisions_per_clip": round(statistics.mean(s["revisions"] for s in scored), 2),
        "revised_words": sum(s["revised_words"] for s in scored),
        "errors": [s["id"] for s in scored if s["error"]],
    }


def evaluate(args):
    manifest = json.loads((CACHE / "manifest.json").read_text())
    if args.only:
        manifest = [c for c in manifest if re.search(args.only, c["id"])]
    subprocess.run(["cargo", "build", "--release", "-q", "-p", "bruh-speech", "--example", "eval"], cwd=ROOT, check=True)
    RESULTS.mkdir(exist_ok=True)
    sub = CACHE / "manifest.run.json"
    sub.write_text(json.dumps(manifest))
    raw = CACHE / f"raw-{args.label}.jsonl"
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    cmd = [str(target / "release/examples/eval"), str(sub), str(raw), "--speed", str(args.speed)]
    if args.tuning:
        cmd += ["--tuning", args.tuning]
    if args.prompt:
        cmd += ["--prompt", args.prompt]
    if args.model:
        cmd += ["--model", args.model]
    if args.server:
        cmd += ["--server", args.server]
    subprocess.run(cmd, check=True)
    scored = []
    for line in raw.read_text().splitlines():
        r = json.loads(line)
        meta = json.loads((CACHE / f"{r['id']}.json").read_text())
        scored.append(score_clip(r, meta))
    summary = summarize(scored)
    (RESULTS / f"{args.label}.json").write_text(json.dumps({"tuning": args.tuning, "prompt": args.prompt, "summary": summary, "clips": scored}, indent=1, ensure_ascii=False))
    for s in scored:
        flag = "" if s["errors"] == s["offline_errors"] else f"  (offline {s['offline_errors']})"
        print(f"{s['id']:<40} err {s['errors']:>2}/{s['ref_words']:<3}{flag:<14} first {s.get('first_text_ms') or 0:>6.0f}  lag {s.get('word_lag_ms') or 0:>6.0f}  final {s['final_ms']:>5.0f}  rev {s['revisions']}")
        if s["errors"]:
            print(f"    ref: {s['reference']}\n    got: {s['final']}\n    off: {s['offline']}")
    print(json.dumps(summary, indent=1))


def compare(args):
    rows = []
    for label in args.labels:
        data = json.loads((RESULTS / f"{label}.json").read_text())
        rows.append((label, data["summary"]))
    keys = [k for k in rows[0][1] if k != "errors"]
    print(f"{'':<22}" + "".join(f"{label:>14}" for label, _ in rows))
    for k in keys:
        print(f"{k:<22}" + "".join(f"{str(s.get(k)):>14}" for _, s in rows))


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)
    sub.add_parser("synth")
    e = sub.add_parser("eval")
    e.add_argument("--label", default="run")
    e.add_argument("--tuning")
    e.add_argument("--prompt")
    e.add_argument("--model")
    e.add_argument("--server", help="a /v1/audio/transcriptions URL; its key in SPEECH_KEY")
    e.add_argument("--speed", type=float, default=1.0)
    e.add_argument("--only")
    c = sub.add_parser("compare")
    c.add_argument("labels", nargs="+")
    args = p.parse_args()
    if args.cmd == "synth":
        asyncio.run(synth(args))
    elif args.cmd == "eval":
        evaluate(args)
    else:
        compare(args)


if __name__ == "__main__":
    main()

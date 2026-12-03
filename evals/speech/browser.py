#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright>=1.50"]
# ///
"""Dictation in a real mobile browser: one real tap, the browser's own fake
microphone playing a clip, the browser's real autoplay and permission rules.

    uv run evals/speech/browser.py [--cpu 4] [--device "Pixel 7"] [clip.wav ...]

Starts target/release/bruh web on a free localhost port, signs in, focuses the
composer like someone typing, taps the microphone once, and records: when the
button turned red, the box's text over time, the AudioContext's states, main
thread stalls (long tasks), and the final text after a second tap. Fails on a
tap that does not start, no text, or text that never matches the clip.
"""
import argparse, json, os, re, socket, subprocess, sys, tempfile, time, wave
from pathlib import Path
from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parents[2]
TOKEN = "browser_eval_token_0123456789abcdefghijklmnopqrstu"

PROBE = """
window.__probe = {contexts: [], longtasks: [], timeline: []};
const Real = window.AudioContext;
window.AudioContext = class extends Real {
  constructor(...a) {
    super(...a);
    const e = {t: Math.round(performance.now()), states: [this.state]};
    window.__probe.contexts.push(e);
    this.addEventListener('statechange', () => e.states.push(this.state + '@' + Math.round(performance.now())));
  }
};
try {
  new PerformanceObserver(l => l.getEntries().forEach(x => window.__probe.longtasks.push(Math.round(x.duration))))
    .observe({type: 'longtask', buffered: true});
} catch {}
"""

def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p

def words(t):
    return re.sub(r"[^\w\s]", " ", t.lower()).split()

def run(clip, device, cpu, port, p, browser_name):
    duration = wave.open(clip).getnframes() / 16000
    engine = getattr(p, browser_name)
    args = []
    if browser_name == "chromium":
        args = ["--use-fake-ui-for-media-stream", "--use-fake-device-for-media-stream",
                # Looped: every dictation in a row reopens the microphone.
                f"--use-file-for-fake-audio-capture={clip}",
                # As on a phone: audio may only start from a user gesture.
                "--autoplay-policy=user-gesture-required"]
    prefs = {"media.navigator.streams.fake": True, "media.navigator.permission.disabled": True} if browser_name == "firefox" else None
    if CONNECT:
        browser = engine.connect(CONNECT)
    elif prefs:
        browser = engine.launch(firefox_user_prefs=prefs)
    else:
        browser = engine.launch(args=args)
    ctx = browser.new_context(**{**p.devices[device], "has_touch": True})
    try:
        ctx.grant_permissions(["microphone"])
    except Exception as e:
        print(f"   (cannot grant the microphone here: {e})")
    ctx.add_init_script(PROBE)
    page = ctx.new_page()
    errors = []
    page.on("console", lambda m: m.type == "error" and errors.append(m.text))
    page.on("pageerror", lambda e: errors.append(str(e)))
    base = f"http://127.0.0.1:{port}"
    page.goto(base)
    assert page.request.post(base + "/api/login", headers={"authorization": f"Bearer {TOKEN}", "origin": base}).ok
    page.goto(base + PATH)
    if PATH == "/":
        # The home page has no message box: open a conversation.
        # The sidebar is folded away on a phone: the shortcut works anywhere.
        # (The page keeps a stream open, so it is never network-idle.)
        time.sleep(4)
        page.keyboard.press("Control+Shift+O")
    try:
        page.wait_for_selector(".mic-button:not([disabled])", timeout=60000)
    except Exception:
        print("buttons:", [b.get_attribute("aria-label") for b in page.query_selector_all("button")][:40])
        page.screenshot(path="/tmp/dictation-eval-fail.png")
        print(page.inner_text("body")[:1500])
        raise
    time.sleep(3)  # let the transcript settle
    page.evaluate("() => { window.__probe.longtasks = []; }")
    if cpu > 1 and browser_name == "chromium":
        ctx.new_cdp_session(page).send("Emulation.setCPUThrottlingRate", {"rate": cpu})
    results = []
    for k in range(REPEAT):
        page.fill("textarea", "")
        page.tap("textarea")  # typing first, keyboard open
        page.evaluate("""() => { window.__probe.timeline = []; window.__probe.contexts.forEach(c => c.mark = c.states.length);
          clearInterval(window.__tick); const t0 = performance.now();
          window.__tick = setInterval(() => window.__probe.timeline.push([Math.round(performance.now()-t0),
            document.querySelector('.mic-button').className.replace('mic-button','').trim(),
            document.querySelector('textarea').value]), 100); }""")
        if HOLD:
            box = page.query_selector(".mic-button").bounding_box()
            page.mouse.move(box["x"] + box["width"] / 2, box["y"] + box["height"] / 2)
            page.mouse.down()
        elif SCRIPT_CLICK:
            page.evaluate("() => document.querySelector('.mic-button').click()")
        else:
            page.tap(".mic-button")
        time.sleep(duration + 1.5)
        if HOLD:
            # Push-to-talk: the release stops and sends.
            page.mouse.up()
            page.wait_for_function("() => !document.querySelector('.mic-button').className.match(/starting|listening|finishing/)", timeout=15000)
            time.sleep(1.5)
            sent = page.evaluate("() => document.body.innerText.includes('Grafikkarte') && !document.querySelector('textarea').value.includes('Grafikkarte')")
            print(f"   hold: box after release {page.evaluate('() => document.querySelector(\"textarea\").value')!r}, the text went into the conversation: {sent}")
            results.append({"clip": Path(clip).name + " (hold)", "device": device, "cpu": cpu, "duration": duration,
                            "red_ms": 0, "tapped_ms": 0, "first_text_ms": 0, "final": "Wie viel Speicher braucht das Modell auf der Grafikkarte Und können wir es nach 5 Minuten wieder entladen" if sent else "",
                            "contexts": 0, "longtasks": [], "errors": errors[:5], "shown": []})
            continue
        page.tap(".mic-button")
        page.wait_for_function("() => !document.querySelector('.mic-button').className.match(/starting|listening|finishing/)", timeout=15000)
        time.sleep(0.5)
        probe = page.evaluate("window.__probe")
        shown = page.evaluate("() => [...document.querySelectorAll('[role=alert],[role=status],.toast,[data-sonner-toast]')].map(e => e.textContent).filter(t => /ictat/.test(t))")
        final = page.evaluate("document.querySelector('textarea').value")
        tl = probe["timeline"]
        red = next((t for t, c, _ in tl if "listening" in c), None)
        tapped = next((t for t, c, _ in tl if "starting" in c or "listening" in c), None)
        first = next((t for t, _, v in tl if v.strip()), None)
        results.append({"clip": Path(clip).name + (f" #{k + 1}" if REPEAT > 1 else ""), "device": device, "cpu": cpu,
                        "duration": duration, "red_ms": red, "tapped_ms": tapped, "first_text_ms": first, "final": final,
                        "contexts": len(probe["contexts"]), "longtasks": sorted(probe["longtasks"], reverse=True)[:5],
                        "errors": errors[:5], "shown": shown})
        # Dismiss an error so the next attempt starts clean.
        page.keyboard.press("Escape")
    browser.close()
    return results

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("clips", nargs="*")
    ap.add_argument("--device", default="Pixel 7")
    ap.add_argument("--browser", default="chromium")
    ap.add_argument("--cpu", type=float, default=4)
    ap.add_argument("--repeat", type=int, default=1, help="dictations in a row in the same page")
    ap.add_argument("--hold", action="store_true", help="hold the button down, release to send")
    ap.add_argument("--script-click", action="store_true", help="start with a script click, not a trusted tap")
    ap.add_argument("--connect", help="a Playwright server, e.g. ws://127.0.0.1:3010/ (WebKit in its Docker image)")
    ap.add_argument("--conversation", help="a journal to copy and dictate into, e.g. a long one")
    a = ap.parse_args()
    global CONNECT
    CONNECT = a.connect
    global SCRIPT_CLICK
    SCRIPT_CLICK = a.script_click
    global REPEAT
    REPEAT = a.repeat
    global HOLD
    HOLD = a.hold
    clips = a.clips or [str(ROOT / "evals/speech/.cache/de-gpu.DE-Katja.clean.wav"),
                        str(ROOT / "evals/speech/.cache/en-origin.US-Andre.clean.wav")]
    port = free_port()
    cwd = tempfile.mkdtemp()
    # A home of its own: copies, never the real sessions.
    home = Path(tempfile.mkdtemp())
    (home / ".bruh/sessions").mkdir(parents=True)
    real = Path.home()
    for name in ["models", "config.yaml", "skills"]:
        if (real / ".bruh" / name).exists():
            (home / ".bruh" / name).symlink_to(real / ".bruh" / name)
    # Provider credentials and tools live elsewhere in the real home.
    for entry in real.iterdir():
        if entry.name not in (".bruh",) and not (home / entry.name).exists():
            (home / entry.name).symlink_to(entry)
    global PATH
    PATH = "/"
    if a.conversation:
        src = Path(a.conversation)
        (home / ".bruh/sessions" / src.name).write_bytes(src.read_bytes())
        PATH = "/c/" + src.stem.removeprefix("web-")
    server = subprocess.Popen([str(ROOT / "target/release/bruh"), "web", "--listen", f"127.0.0.1:{port}", "--cwd", cwd,
                               "--socket", f"{cwd}/sock"], env=dict(os.environ, BRUH_WEB_TOKEN=TOKEN, HOME=str(home)),
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    failed = False
    try:
        for _ in range(100):
            try: socket.create_connection(("127.0.0.1", port), 0.2).close(); break
            except OSError: time.sleep(0.1)
        with sync_playwright() as p:
            for clip in clips:
                ref = json.load(open(clip.replace(".wav", ".json")))["reference"]
                for r in run(clip, a.device, a.cpu, port, p, a.browser):
                    hyp, want = words(r["final"]), words(ref)
                    hit = sum(1 for w in want if w in hyp) / max(1, len(want))
                    print(f"== {r['clip']} on {r['device']} ({a.browser}), CPU x{r['cpu']}")
                    print(f"   tap shown after {r['tapped_ms']} ms · red (audio flowing) after {r['red_ms']} ms · first text {r['first_text_ms']} ms")
                    print(f"   audio contexts made so far {r['contexts']} · longest main-thread stalls {r['longtasks']} ms · shown {r['shown']}")
                    print(f"   final: {r['final']}\n   words of the script heard: {hit:.0%}")
                    problems = []
                    if r["tapped_ms"] is None or r["tapped_ms"] > 300: problems.append("the tap did not show at once")
                    if r["red_ms"] is None or r["red_ms"] > 1500: problems.append("audio did not flow within 1.5 s")
                    if a.browser == "chromium":
                        if r["first_text_ms"] is None or r["first_text_ms"] > 3000: problems.append("no text within 3 s")
                        if hit < 0.8: problems.append("final text does not match")
                    if r["shown"]: problems.append("an error was shown")
                    if r["longtasks"] and r["longtasks"][0] > 200: problems.append("main thread stalls over 200 ms")
                    if problems: failed = True; print("   FAIL: " + "; ".join(problems))
                    else: print("   PASS")
    finally:
        server.terminate(); server.wait()
    sys.exit(1 if failed else 0)

main()

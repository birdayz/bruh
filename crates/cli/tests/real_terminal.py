"""Offline Kitty/Foot resize regression, on its own invisible compositor.

No existing terminal, desktop, config, session or browser is touched. Called by
real_terminal.rs with the binary Cargo built. Failed runs retain their logs.
"""

import fcntl
import json
import os
import pathlib
import random
import re
import select
import shutil
import signal
import subprocess
import struct
import sys
import termios
import tempfile
import time
import unicodedata


def main():
    kind = sys.argv[2] if len(sys.argv) > 2 else "kitty"
    assert kind in ("kitty", "foot"), kind
    profile = sys.argv[3] if len(sys.argv) > 3 else "normal"
    panels = profile == "panels"
    streaming = profile == "stream"
    clipboard = profile == "clipboard"
    hyperlinks = profile == "hyperlinks"
    height_only = profile == "height"
    stress = profile in ("stress", "stress-immediate", "stress-generic")
    seed = int(os.environ.get("BRUH_TERMINAL_STRESS_SEED", "17"))
    rng = random.Random(seed)
    tools = profile in ("tools", "tools-drag", "tools-drag-immediate")
    drag = profile in ("tools-drag", "tools-drag-immediate")
    narrow = height_only or tools or profile in ("narrow", "panels", "stream", "clipboard")
    root = pathlib.Path(tempfile.mkdtemp(prefix=f"bruh-real-{kind}-"))
    (root / "runtime").mkdir(mode=0o700)
    (root / "home").mkdir()
    (root / "config").write_text(
        "output HEADLESS-1 mode 1200x800\nseat seat0 fallback true\n"
        "default_border none\nfont monospace 10\nxwayland disable\nfloating_modifier Mod4 normal\n"
    )
    (root / "script.json").write_text('{"window":200000,"steps":[]}')
    with (root / "resume.jsonl").open("w") as out:
        out.write(json.dumps(dict(format="bruh-session", version=3,
                                  meta=dict(provider=dict(type="mock", name="default"), model="mock-1", cwd=str(root)))) + "\n")
        for i in range(0 if hyperlinks else 80):
            # Short durable markers isolate live-tail reflow in the narrow case;
            # the normal case separately checks long, nested transcript rows.
            message = (f"row-{i:03}" if narrow else
                       f"- **checkpoint-{i:03}**\n  - " + " ".join(
                           f"word-{i:03}-{j:02}" for j in range(30)))
            out.write(json.dumps(dict(kind="item", data=dict(type="message", role="assistant",
                                      text=message))) + "\n")

    if hyperlinks:
        restored_target = "https://example.com/oauth/restored?force_reauthorization=true&scopes=" + "read%3Aissue%3Ajira%2C" * 40
        streamed_target = "https://example.com/oauth/streamed?force_reauthorization=true&scopes=" + "write%3Aissue%3Ajira%2C" * 40
        label = "Restore the account " + "with the complete authorization destination " * 3
        with (root / "resume.jsonl").open("a") as out:
            out.write(json.dumps(dict(kind="item", data=dict(type="message", role="assistant",
                                      text=f"[{label}]({restored_target})"))) + "\n")
        live_response = f"[Stream the account authorization]({streamed_target})\n\nSTREAM-LIVE\n\n"
        (root / "script.json").write_text(json.dumps(dict(window=200000, steps=[
            dict(text=live_response, chunk=31, finish_gate=dict(
                entered=str(root / "response-entered"), release=str(root / "response-release")))])))
        opener = root / "open-url"
        opener.write_text(f'#!/bin/sh\nprintf "%s" "$1" > {root}/opened-url\n')
        opener.chmod(0o700)

    if panels:
        sessions = root / "home" / ".bruh" / "sessions"
        sessions.mkdir(parents=True)
        header = json.dumps(dict(format="bruh-session", version=3,
                                meta=dict(provider=dict(type="mock", name="default"), model="mock-1", cwd="/projects/bruh"))) + "\n"
        for name in ["browser-profiles", "streaming-markdown", "oauth-reconnect", "session-catalog"]:
            (sessions / f"{name}.jsonl").write_text(header)
        (sessions.parent / "config.yaml").write_text(
            "version: 1\nmcp:\n  docs:\n    stdio:\n      command: /nonexistent/offline-fixture\n"
            "  weather:\n    enabled: false\n    http:\n      url: https://example.com/mcp\n"
            "  workspace:\n    enabled: false\n    stdio:\n      command: offline-fixture\n")
    # The resize checks inspect every resumed entry in native scrollback.
    config = root / "home" / ".bruh" / "config.yaml"
    config.parent.mkdir(exist_ok=True)
    with config.open("a") as out:
        out.write("tui:\n  renderer: inline\n  scrollback-items: 0\n")
    if streaming:
        answer = "| Heading | Value |\n| --- | --- |\n" + "".join(
            f"| record-{i:02} | detail {i:02} |\n" for i in range(70)) + "\n\nStream finished."
        (root / "script.json").write_text(json.dumps(dict(window=200000, steps=[
            dict(text=answer, chunk=9, delta_delay_ms=35, usage=dict(input=100, output=300)),
            dict(text="Second turn done.", chunk=3, delta_delay_ms=10)])))

    if height_only:
        (root / "script.json").write_text(json.dumps(dict(window=200000, steps=[
            dict(text="After height-only resize.")])))

    if clipboard:
        (root / "script.json").write_text(json.dumps(dict(window=200000, steps=[
            dict(text="Clipboard first answer.", delay_ms=3500, chunk=3, delta_delay_ms=30),
            dict(text="Clipboard queue answered.", chunk=3, delta_delay_ms=30),
            dict(text="Clipboard later answer.")])))

    if tools:
        calls = []
        for i in range(2):
            cmd = (f"touch {root}/ready-{i}; "
                   f"while [ ! -e {root}/release-{i} ]; do sleep 0.02; done; "
                   f"printf 'tool-result-{i}\\n'")
            calls.append(dict(id=f"call-{i}", name="bash", args=json.dumps(dict(command=cmd))))
        answer = "```js\n" + "".join(
            f"const code{i:03} = {{value: '" + "x" * 160 + f"'}}; // end{i:03}\n"
            for i in range(60)) + "```"
        (root / "script.json").write_text(json.dumps(dict(window=200000, steps=[
            dict(text=answer, chunk=31, delta_delay_ms=1, calls=calls),
            dict(text="Tools finished.", delay_ms=500),
            dict(text="Later turn finished.")])))

    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("BRUH_", "KITTY_"))
           and k not in ("SWAYSOCK", "WAYLAND_DISPLAY", "DISPLAY")}
    env.update(HOME=str(root / "home"), XDG_RUNTIME_DIR=str(root / "runtime"),
               WLR_BACKENDS="headless", WLR_HEADLESS_OUTPUTS="1",
               WLR_RENDERER="pixman", WLR_LIBINPUT_NO_DEVICES="1")
    if tools:
        # Tool calls must not execute the machine's login-profile hooks (some
        # start services), nor query the user's interactive shell for PATH.
        (root / "bin").mkdir()
        bash = root / "bin" / "bash"
        bash.write_text("#!/bin/sh\nexec /bin/bash --noprofile --norc \"$@\"\n")
        bash.chmod(0o755)
        env.update(SHELL="", BASH_ENV="", ENV="", PATH=str(root / "bin") + ":" + env["PATH"])
    sway_bin = shutil.which("sway")
    swaymsg = shutil.which("swaymsg")
    terminal_bin = shutil.which(kind)
    wtype = shutil.which("wtype")
    assert sway_bin and swaymsg and terminal_bin, f"install Sway and {kind} to run this test"
    assert kind != "foot" or wtype, "install wtype to drive Foot's capture key"
    if drag:
        subprocess.run(["cc", "-Wall", "-Wextra", "-Werror",
                        str(pathlib.Path(__file__).with_name("virtual_pointer.c")),
                        "-o", str(root / "pointer"), "-lwayland-client"],
                       check=True, timeout=30)
    log = (root / "sway.log").open("w")
    compositor = subprocess.Popen(
        [sway_bin, "--unsupported-gpu", "-c", str(root / "config")],
        env=env, cwd=root, stdout=log, stderr=log, start_new_session=True,
    )
    sock = root / "runtime" / f"sway-ipc.{os.getuid()}.{compositor.pid}.sock"
    kittysock = root / "kitty.sock"
    child = None
    terminal = None
    pointer = None
    terminal_log = None
    succeeded = False
    alternate = False

    def command(args):
        return subprocess.check_output(args, env=env, cwd=root, text=True,
                                       stderr=subprocess.PIPE, timeout=5)

    def wm(*args):
        return command([swaymsg, "-s", str(sock), *args])

    def rc(*args):
        return command([terminal_bin, "@", "--to", f"unix:{kittysock}", *args])

    def keys(*args):
        # Allow the virtual keyboard to acquire focus before sending its keys.
        return command([wtype, "-s", "150", *args, "-s", "100"])

    def press(key):
        if kind == "kitty":
            codes = {"ctrl-s": "\x13", "ctrl-k": "\x0b", "ctrl-h": "\x1b[104;5u", "ctrl-p": "\x10", "ctrl-m": "\x1b[109;5u",
                     "ctrl-c": "\x03", "enter": "\r", "esc": "\x1b", "down": "\x1b[B",
                     "backspace": "\x7f", "left": "\x1b[D", "right": "\x1b[C",
                     "home": "\x1b[H", "delete": "\x1b[3~"}
            return rc("send-text", "--", codes[key])
        if key.startswith("ctrl-"):
            return keys("-M", "ctrl", "-k", key[-1], "-m", "ctrl")
        return keys("-k", {"enter": "Return", "esc": "Escape", "down": "Down",
                           "backspace": "BackSpace", "left": "Left", "right": "Right",
                           "home": "Home", "delete": "Delete"}[key])

    def type_text(value):
        return rc("send-text", "--bracketed-paste", "enable", "--", value) if kind == "kitty" else keys(value)

    def paste_clipboard(value):
        # Use the actual Wayland clipboard and the terminal's paste binding.
        # Sending bracket delimiters ourselves misses LF-to-CR translation.
        subprocess.run(["wl-copy", "--type", "text/plain;charset=utf-8"],
                       input=value, text=True, check=True, env=env, cwd=root, timeout=5)
        if kind == "kitty":
            rc("action", "paste_from_clipboard")
        else:
            keys("-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl")

    def capture(name):
        # Optional visual inspection, only of this private compositor.
        directory = os.environ.get("BRUH_TERMINAL_SCREENSHOTS")
        if directory:
            destination = pathlib.Path(directory)
            destination.mkdir(parents=True, exist_ok=True)
            command(["grim", "-o", "HEADLESS-1", str(destination / f"{kind}-{name}.png")])

    def dimensions():
        fd = os.open(f"/proc/{child}/fd/0", os.O_RDONLY | os.O_NOCTTY)
        try:
            size = struct.unpack("HHHH", fcntl.ioctl(fd, termios.TIOCGWINSZ, bytes(8)))
            return size[1], size[0]
        finally:
            os.close(fd)

    def columns():
        if kind == "kitty":
            return json.loads(rc("ls"))[0]["tabs"][0]["windows"][0]["columns"]
        fd = os.open(f"/proc/{child}/fd/0", os.O_RDONLY | os.O_NOCTTY)
        try:
            size = fcntl.ioctl(fd, termios.TIOCGWINSZ, bytes(8))
            return struct.unpack("HHHH", size)[1]
        finally:
            os.close(fd)

    def pointer_reply(expected):
        assert select.select([pointer.stdout], [], [], 5)[0], "virtual pointer did not reply"
        reply = pointer.stdout.readline().strip()
        assert reply == expected, ("virtual pointer", reply, pointer.poll())

    def point(op, x, y):
        pointer.stdin.write(f"{op} {x} {y}\n")
        pointer.stdin.flush()
        pointer_reply("ok")

    def foot_rect():
        def find(node):
            if node.get("app_id") == "foot":
                return node["rect"]
            for child in node.get("nodes", []) + node.get("floating_nodes", []):
                found = find(child)
                if found:
                    return found
        return find(json.loads(wm("-t", "get_tree")))

    def settle_window():
        # Sway's rect can lead Foot's configure/ack and ioctl by several frames.
        # Do not mistake a transient width for the width to restore later.
        previous = None
        since = time.monotonic()

        def settled():
            nonlocal previous, since
            rect = foot_rect()
            now = (rect["width"], rect["height"], columns())
            if now != previous:
                previous, since = now, time.monotonic()
            return now[0] >= 1000 and now[2] >= 90 and time.monotonic() - since >= 0.25

        wait(settled, "settled wide floating window")

    def drag_window(burst, during):
        wm("resize set width 1100 px height 700 px, move position 50 50")
        settle_window()
        point("a", 1090, 690)
        modifier = subprocess.Popen([wtype, "-s", "150", "-M", "logo", "-s", "60000"], env=env)
        geometries = []
        try:
            time.sleep(0.35)  # let Sway attach the keyboard before its modifier
            assert modifier.poll() is None, "modifier keyboard exited"
            point("b", 273, 1)  # BTN_RIGHT, with Super held
            for step, direction in enumerate([-1] * 50 + [1] * 50):
                point("m", direction * 10, direction * 7)
                if step % 10 == 0:
                    rect = foot_rect()
                    geometries.append((rect["width"], rect["height"], columns()))
                if step == 20 and burst % 3 == 2:
                    # A hand can pause without releasing the button. Allow a
                    # recovery here, then resume moving the freshly painted UI.
                    time.sleep(0.35)
                if step == 35:
                    during()
                # Deliberately no settled-screen wait between motions. Foot's
                # default resize debounce can leave ioctl at the OLD width.
                time.sleep([0.001, 0.008, 0.016][burst % 3])
        finally:
            try:
                point("b", 273, 0)
            finally:
                modifier.terminate()
                modifier.wait(timeout=5)
                (root / f"drag-{burst}-geometry.json").write_text(json.dumps(geometries))
        assert len({g[0] for g in geometries}) >= 5, ("drag never resized the window", geometries)
        wm("resize set width 1100 px height 700 px")
        settle_window()

    def text():
        if kind == "kitty":
            return rc("get-text", "--extent", "all")
        capture = root / "capture.txt"
        capture.unlink(missing_ok=True)
        keys("-k", "F11" if alternate else "F12")
        # An empty startup frame is a completed capture too. Let the caller
        # request another frame rather than waiting forever on this empty file.
        return wait(lambda: [capture.read_text()] if capture.exists() else None,
                    "scrollback capture")[0]

    def wait(predicate, description):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            try:
                value = predicate()
                if value:
                    return value
            except (subprocess.SubprocessError, OSError, json.JSONDecodeError):
                pass
            assert compositor.poll() is None, (root / "sway.log").read_text()
            time.sleep(0.04)
        raise AssertionError("timed out waiting for " + description)

    def stable_text():
        previous = None
        since = time.monotonic()

        def settled():
            nonlocal previous, since
            now = text()
            if now != previous:
                previous, since = now, time.monotonic()
            return now if time.monotonic() - since >= 0.16 else None

        return wait(settled, "stable terminal text")

    try:
        wait(sock.exists, "compositor socket")
        env["WAYLAND_DISPLAY"] = wait(
            lambda: next((p for p in (root / "runtime").glob("wayland-*")
                          if p.is_socket()), None), "Wayland socket").name
        if drag:
            pointer = subprocess.Popen([str(root / "pointer")], env=env, stdin=subprocess.PIPE,
                                       stdout=subprocess.PIPE, text=True)
            pointer_reply("ready")
        app = [str(pathlib.Path(sys.argv[1]).resolve()),
               "--provider", "mock/default", "--no-context-files",
               "--no-browser", "--no-desktop", "--resume", str(root / "resume.jsonl")]
        app += ["--storage", "sqlite-jsonl"] if panels or clipboard else ["--no-session"]
        if kind == "kitty":
            cmd = [terminal_bin, "--config", "NONE", "--listen-on", f"unix:{kittysock}",
                   "-o", "allow_remote_control=yes", "-o", "linux_display_server=wayland",
                   "-o", "font_size=12", "-o", "scrollback_lines=10000",
                   # Trusted offline paste fixtures must reach bruh unchanged.
                   # Kitty versions differ on whether TAB as well as CR opens
                   # a confirmation overlay; that overlay is not under test.
                   *(["-o", "paste_actions=no-op"] if clipboard else []), *app]
        else:
            config = root / "foot.ini"
            config.write_text(
                "[main]\nfont=monospace:size=12\n"
                + ("term=xterm-256color\n" if profile == "stress-generic" else "")
                + ("resize-delay-ms=0\n" if profile in ("tools-drag-immediate", "stress-immediate") else "")
                + "[scrollback]\nlines=10000\n"
                f'[key-bindings]\npipe-scrollback=[sh -c "cat > {root}/capture.txt"] F12\n'
                f'pipe-visible=[sh -c "cat > {root}/capture.txt"] F11\n'
                + (f'show-urls-launch=Control+i\n[url]\nlabel-letters=abcdefghijklmnopqrsuvwxyz\nlaunch={root}/open-url ${{url}}\n' if hyperlinks else "")
            )
            cmd = [terminal_bin, "-c", str(config), "sh", "-c",
                   f'echo $$ > {root}/child.pid; exec "$@"', "sh", *app]
        env["BRUH_MOCK_SCRIPT"] = str(root / "script.json")
        # Own the terminal too: deleting its runtime directory before it has
        # exited races its shutdown writes, even after the compositor exits.
        terminal_log = (root / f"{kind}.log").open("w")
        terminal = subprocess.Popen(cmd, env=env, cwd=root, stdout=terminal_log,
                                    stderr=terminal_log, start_new_session=True)
        if kind == "kitty":
            wait(kittysock.exists, "terminal socket")
            child = json.loads(rc("ls"))[0]["tabs"][0]["windows"][0]["pid"]
        else:
            wait(lambda: '"app_id": "foot"' in wm("-t", "get_tree"), "Foot window")
            child = int(wait(lambda: (root / "child.pid").read_text(), "child PID"))
        wait(lambda: "WAITING" in text(), "application prompt")
        initial_columns = columns()
        initial_dimensions = dimensions()
        if hyperlinks:
            def open_link(stage, expected, hint, live=False):
                if not live:
                    stable_text()
                opened = root / "opened-url"
                opened.unlink(missing_ok=True)
                press("ctrl-i")
                keys(hint)
                actual = wait(lambda: opened.read_text() if opened.exists() else None,
                              f"{stage} URL launch (hint {hint})")
                assert actual == expected, (stage, "wrong, truncated or corrupted URL", actual, expected)
                assert "https://example.com" not in text(), (stage, "raw destination leaked into the label")

            open_link("restored Markdown", restored_target, "a")
            type_text("continue")
            press("enter")
            wait((root / "response-entered").exists, "provider completion gate")
            wait(lambda: "STREAM-LIVE" in text() and "PROVIDR" in text(), "live Markdown stream")
            now = text()
            assert "PROVIDR" in now and "WAITING" not in now, now
            open_link("gated live streamed Markdown", streamed_target, "a", live=True)
            open_link("restored Markdown beside live response", restored_target, "b", live=True)
            now = text()
            assert "PROVIDR" in now and "WAITING" not in now, now
            (root / "response-release").touch()
            wait(lambda: "STREAM-LIVE" in text() and "WAITING" in text(), "completed Markdown stream")
            open_link("completed streamed Markdown", streamed_target, "a")
            wm("output", "HEADLESS-1", "mode", "640x600")
            wait(lambda: columns() != initial_columns and "WAITING" in text(), "narrow replay")
            open_link("narrow streamed replay", streamed_target, "a")
            press("ctrl-l")
            wait(lambda: "WAITING" in text(), "explicit redraw")
            open_link("redrawn streamed Markdown", streamed_target, "a")
            succeeded = True
            return
        if clipboard:
            for glyph in ["é", "👩‍💻", "🇩🇪", "👍🏽", "1️⃣"]:
                paste_clipboard("edit-" + glyph + "Z")
                wait(lambda: "edit-" in text(), "Unicode edit draft")
                press("left")
                press("backspace")
                wait(lambda: "> edit-Z" in text(), "whole-grapheme backspace")
                press("ctrl-c")
                wait(lambda: "edit-" not in text(), "clear Unicode edit draft")
                paste_clipboard(glyph + "Z")
                press("home")
                press("delete")
                wait(lambda: "> Z" in text(), "whole-grapheme delete")
                press("ctrl-c")
                wait(lambda: "> Z" not in text(), "clear deletion draft")
            for separator in ["\n", "\r\n", "\r"]:
                paste_clipboard(separator.join(["clip-first", "\t日本 é 👩‍💻", "clip-last"]))
                try:
                    wait(lambda: "clip-last" in text(), "clipboard draft")
                except AssertionError:
                    (root / "last-screen.txt").write_text(text())
                    capture("clipboard-failure")
                    raise
                now = stable_text()
                rows = [unicodedata.normalize("NFC", row.rstrip()) for row in now.splitlines()]
                assert "> clip-first" in rows, (repr(separator), now)
                assert "      日本 é 👩‍💻" in rows, (repr(separator), now)
                assert "  clip-last" in rows, (repr(separator), now)
                capture("clipboard-draft")
                press("ctrl-c")
                wait(lambda: "clip-last" not in text(), "cleared clipboard draft")
            paste_clipboard("\n".join(f"long-clip-{i:02}" for i in range(30)))
            wait(lambda: "long-clip-29" in text(), "cropped long paste")
            now = stable_text()
            assert "long-clip-00" not in now, now
            press("ctrl-c")
            wait(lambda: "long-clip-29" not in text(), "cleared long paste")
            first = "\tclip-first\n\t日本 é 👩‍💻\nclip-last  \n\n"
            paste_clipboard(first)
            wait(lambda: "clip-last" in text(), "first message")
            press("enter")
            wait(lambda: "PROVIDR" in text(), "provider holding first request")
            queued = "queued-clip-first\n\tqueued-clip-body\nqueued-clip-last"
            paste_clipboard(queued)
            press("enter")
            wait(lambda: "⇢ queued-clip-first … (+2 lines)" in text(), "multiline queue preview")
            draft = "draft-clip-first\n\tdraft-clip-body\ndraft-clip-last"
            paste_clipboard(draft)
            wait(lambda: "draft-clip-last" in text(), "draft while streaming")
            for size in ["500x600", "1400x850", "1200x800"]:
                before = columns()
                wm("output", "HEADLESS-1", "mode", size)
                wait(lambda: columns() != before, "clipboard resize")
                now = text()
                assert "draft-clip-last" in now, now
            wait(lambda: "Clipboard queue answered." in text(), "queued message delivered")
            press("enter")
            wait(lambda: "Clipboard later answer." in text(), "later turn")
            now = stable_text()
            (root / "last-screen.txt").write_text(now)
            rows = [row.rstrip() for row in now.splitlines()]
            for row in [">     clip-first", "      日本 é 👩‍💻", "  clip-last",
                        "> queued-clip-first", "      queued-clip-body", "  queued-clip-last",
                        "> draft-clip-first", "      draft-clip-body", "  draft-clip-last"]:
                assert sum(unicodedata.normalize("NFC", actual) == unicodedata.normalize("NFC", row)
                           for actual in rows) == 1, (row, now)
            assert now.count("WAITING") == 1, now
            assert "⇢" not in now, now
            items = [json.loads(line) for line in (root / "resume.jsonl").read_text().splitlines()]
            users = [item["data"]["text"] for item in items if item.get("kind") == "item"
                     and item["data"].get("role") == "user"]
            assert users == [first, queued, draft], users
            capture("clipboard-later")
            succeeded = True
            return
        if tools:
            type_text("Run gated tools")
            press("enter")
            for i in range(2):
                wait(lambda: (root / f"ready-{i}").exists(), f"tool {i} started")
            type_text("unsubmitted-draft")
            wait(lambda: "unsubmitted-draft" in text(), "inflight draft")
            if drag:
                wm("floating enable")
                time.sleep(0.2)  # consume the initial floating configure before resizing

            def check(stage, phase, pending):
                now = text()  # stable_text cannot settle an animated spinner
                (root / f"{stage}.txt").write_text(now)
                capture(f"{profile}-{stage}")
                compact = re.sub(r"\s+", "", now)
                phases = sum(compact.count(p) for p in ("WAITING", "PROVIDR", "TOOLCLL"))
                assert phases == 1, (stage, "status entered scrollback")
                spinners = sum(0x2801 <= ord(c) <= 0x28ff for c in now)
                assert spinners == pending, (stage, "stranded or missing tool spinner", spinners, pending)
                assert compact.count(phase) == 1, (stage, phase)
                assert compact.count("unsubmitted-draft") == 1, (stage, "duplicated draft")
                for n in range(80):
                    assert compact.count(f"row-{n:03}") == 1, (stage, n, "lost transcript")
                for n in range(60):
                    for marker in (f"code{n:03}", f"end{n:03}"):
                        assert compact.count(marker) == 1, (stage, marker, "lost or duplicated code")
                # All captures include native scrollback, not just the viewport.
                # A still-visible but stranded old prompt must fail too.
                rows = [row.rstrip() for row in now.splitlines()]
                prompts = [i for i, row in enumerate(rows) if row == "> unsubmitted-draft"]
                assert len(prompts) == 1, (stage, prompts)
                assert phase in rows[prompts[0] + 1], (stage, "status detached from prompt")
                return now

            for burst in range(6):
                def release():
                    # Reverse completion order, with output arriving DURING the
                    # drag, not after the window and application have settled.
                    if burst == 2:
                        (root / "release-1").touch()
                if drag:
                    drag_window(burst, release)
                else:
                    time.sleep(0.15)
                    release()
                if burst >= 2:
                    # Wait for the UI to consume completion, not for the result
                    # row itself: a lost row must fail an assertion, not merely
                    # time out while waiting for the bug to disappear.
                    wait(lambda: "tools 1/2" in text(), "second tool completion consumed")
                now = check(f"running-{burst}", "TOOLCLL", 2 if burst < 2 else 1)
                if burst >= 2:
                    assert sum(row.strip() == "tool-result-1" for row in now.splitlines()) == 1, (
                        burst, "completed tool output lost or duplicated")

            (root / "release-0").touch()
            wait(lambda: "Tools finished." in text() and "WAITING" in text(), "tool turn finished")
            now = check("complete", "WAITING", 0)
            for i in range(2):
                assert sum(row.strip() == f"tool-result-{i}" for row in now.splitlines()) == 1, now
            press("ctrl-c")
            type_text("Another turn")
            press("enter")
            wait(lambda: "Later turn finished." in text(), "later turn")
            now = stable_text()
            (root / "last-screen.txt").write_text(now)
            assert now.count("WAITING") == 1 and "TOOLCLL" not in now and "PROVIDR" not in now, now
            assert "unsubmitted-draft" not in now, now
            succeeded = True
            return
        if panels:
            type_text(":name Terminal rendering polish")
            press("enter")
            wait(lambda: "session named:" in text(), "session name")
        if streaming:
            type_text("Render the table")
            press("enter")
            wait(lambda: "record-01" in text(), "streaming table")
        draft = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima"
        if stress:
            draft = ""
        else:
            type_text(draft)
            wait(lambda: "lima" in text(), "typed draft")
        sizes = (["130x600", "1300x850", "200x300", "1500x900", "100x650", "800x650"]
                 if narrow else ["500x600", "1300x850", "700x450", "1500x900", "800x650"]) * 4
        if streaming:
            sizes = ["700x450", "1400x850", "500x600", "1000x700"] * 3
        if height_only:
            sizes = [f"1200x{h}" for h in [160, 800, 120, 800, 240, 800]] * 2
        if stress:
            sizes = ["1200x800"] * int(os.environ.get("BRUH_TERMINAL_STRESS_ROUNDS", "80"))
        geometry_log = []
        for i, size in enumerate(sizes):
            if stress:
                # Cross the recovery quiet period repeatedly, rather than only
                # resizing before a recovery or after a fully settled frame.
                # Empty drafts cover the idle prompt in the reported screenshot;
                # all 2,400 durable word markers must survive every burst.
                burst = []
                for _ in range(12):
                    width, height = rng.randrange(450, 1550), rng.randrange(250, 950)
                    delay = rng.choice([0, .01, .08, .1, .11, .15, .2])
                    burst.append([width, height, delay])
                    wm("output", "HEADLESS-1", "mode", f"{width}x{height}")
                    time.sleep(delay)
                geometry_log.append(burst)
                (root / "stress-geometry.json").write_text(json.dumps(
                    dict(seed=seed, bursts=geometry_log)))
            if height_only and size != "1200x800":
                # The blank held rows count too: shrinking below this frame
                # moves DECSC's origin above Foot's visible grid. Clear the
                # expanded draft first so no live text needs to enter history.
                paste_clipboard("\n" + "\n".join(f"expanded-{n}" for n in range(11)))
                wait(lambda: "expanded-10" in text(), "expanded draft")
                press("ctrl-c")
                type_text(draft)
                wait(lambda: "lima" in text(), "short draft in held frame")
            if panels:
                shortcut, heading = [("ctrl-s", "Resume session"), ("ctrl-p", "Choose model"),
                                     ("ctrl-m", "Manage MCP")][i % 3]
                press(shortcut)
                alternate = True
                wait(lambda: heading in text(), heading)
                if i < 3:
                    capture(shortcut)
            before = dimensions()
            # Half the resizes happen with the frontend stopped, so no renderer
            # race can conceal how the terminal transforms the existing frame.
            paused = i % (4 if height_only else 2) == 0
            if paused:
                os.kill(child, signal.SIGSTOP)
                wait(lambda: "T (stopped)" in pathlib.Path(f"/proc/{child}/status").read_text(),
                     "stopped application")
            wm("output", "HEADLESS-1", "mode", size)
            wait(lambda: dimensions() == initial_dimensions if stress else dimensions() != before,
                 "terminal configure")
            if paused:
                os.kill(child, signal.SIGCONT)
            if panels:
                # Resize again while the alternate screen owns the window, then
                # restore a width where the full draft/status are observable.
                wm("output", "HEADLESS-1", "mode", "1200x800")
                wait(lambda: columns() == initial_columns, "wide panel")
                press("esc")
                alternate = False
                wait(lambda: "WAITING" in text(), "return from panel")
            if streaming:
                time.sleep(0.15)
            if not streaming:
                # A stable native reflow is not a completed application replay.
                # Large histories are rendered off-wire after the resize gate;
                # wait for the live frame before measuring terminal silence.
                wait(lambda: "WAITING" in text(), "restored live frame")
            now = text() if streaming else stable_text()
            (root / "last-screen.txt").write_text(now)
            compact = re.sub(r"\s+", "", now)
            for n in range(80):
                if narrow:
                    assert compact.count(f"row-{n:03}") == 1, (size, n, "see last-screen.txt")
                else:
                    assert compact.count(f"checkpoint-{n:03}") == 1, (size, n, "see last-screen.txt")
                    for j in range(30):
                        marker = f"word-{n:03}-{j:02}"
                        # A real terminal may split a word across physical rows.
                        # Count its cells, not incidental capture line breaks.
                        assert compact.count(marker) == 1, (size, marker, "see last-screen.txt")
            width = columns()
            if not narrow and width >= 80:
                # Not merely lossless cells: the old narrow wrapping must be
                # gone. Native history must contain fresh wide physical rows.
                for n in range(80):
                    wide_run = " ".join(f"word-{n:03}-{j:02}" for j in range(5))
                    assert any(wide_run in row for row in now.splitlines()), (
                        size, n, "history retained its narrow layout")
            for word in draft.split():
                count = len(re.findall(r"\b" + word + r"\b", now))
                # At ten columns the editor legitimately crops the beginning
                # of this draft to keep its caret in the ten-row prompt budget.
                # Nothing may be duplicated, and widening must restore it all.
                assert count <= 1, (size, word, now)
                if width >= 20 and not streaming:
                    assert count == 1, (size, word, now)
            phases = sum(compact.count(phase) for phase in ("WAITING", "PROVIDR", "TOOLCLL"))
            assert phases == 1, (i, size, "status entered scrollback; see last-screen.txt")
            if stress:
                assert sum(row.strip() == ">" for row in now.splitlines()) == 1, (
                    i, seed, "prompt entered scrollback; see last-screen.txt")
            if streaming:
                assert compact.count("Heading") == 1, (size, "table header vanished or duplicated")
        if streaming:
            wait(lambda: "Stream finished." in text(), "finished stream")
            press("ctrl-c")  # clear, not submit, the preserved draft
            type_text("second")
            press("enter")
            wait(lambda: "Second turn done." in text(), "second turn")
            now = stable_text()
            (root / "last-screen.txt").write_text(now)
            compact = re.sub(r"\s+", "", now)
            for i in range(70):
                assert compact.count(f"record-{i:02}") == 1, (i, "table row lost or repeated")
            assert sum(compact.count(phase) for phase in ("WAITING", "PROVIDR", "TOOLCLL")) == 1, "stale status in scrollback"
        if height_only:
            # Widening and a later turn must not conceal stale live furniture
            # that was already committed to native history during the shrink.
            press("ctrl-c")
            type_text("continue")
            press("enter")
            wait(lambda: "After height-only resize." in text(), "later turn")
            now = stable_text()
            assert now.count("WAITING") == 1, "stale status in scrollback after later turn"
        succeeded = True
    finally:
        if child is not None:
            try:
                os.kill(child, signal.SIGCONT)
                os.kill(child, signal.SIGTERM)
            except ProcessLookupError:
                pass
        if terminal is not None:
            terminal.terminate()
            try:
                terminal.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(terminal.pid, signal.SIGKILL)
                terminal.wait()
        if terminal_log is not None:
            terminal_log.close()
        try:
            wm("exit")
        except (OSError, subprocess.SubprocessError):
            pass
        try:
            compositor.wait(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(compositor.pid, signal.SIGKILL)
            compositor.wait()
        if pointer is not None:
            pointer.terminate()
            pointer.wait(timeout=5)
        log.close()
        if succeeded:
            shutil.rmtree(root)
        else:
            print(f"Real-terminal logs: {root}", file=sys.stderr)


if __name__ == "__main__":
    main()

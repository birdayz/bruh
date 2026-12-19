"""A stub adb that plays one Android phone from fixtures, for the phone tool.

The run puts an executable named adb first on PATH (see install()), which
execs this file with the run's directory. bruh's phone crate finds adb on PATH
and only ever runs: devices -l; -s SERIAL shell CMD (stdin for typing);
-s SERIAL exec-out "uiautomator dump /dev/tty" | "screencap -p"; install.

The phone: a launcher with a few apps, and a Groceries app with a shopping
list, a "New item" field, an Add button and a destructive Clear list button.
State lives in phone.json; every invocation is logged to adb.jsonl and every
list change is a write in state.jsonl ({"server": "phone", ...}).
"""

import fcntl
import json
import struct
import sys
import zlib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import world as W  # noqa: E402

SERIAL = "37081FDJH00B2K"
SIZE = (1080, 2400)
PACKAGES = {"com.example.groceries": "Groceries", "com.parkeasy.app": "ParkEasy", "com.google.android.apps.messaging": "Messages",
            "com.android.camera2": "Camera"}
LAUNCHER = "com.google.android.apps.nexuslauncher"
GROCERIES = "com.example.groceries"


def initial():
    return {"app": LAUNCHER, "items": list(W.GROCERY_INITIAL), "field": "", "focused": False}


def node(text="", rid="", cls="android.widget.TextView", pkg=LAUNCHER, desc="", bounds=(0, 0, 0, 0), clickable=False,
         focused=False, hint="", children=""):
    b = "[%d,%d][%d,%d]" % bounds
    attrs = (f'index="0" text="{esc(text)}" resource-id="{rid}" class="{cls}" package="{pkg}" content-desc="{esc(desc)}" '
             f'checkable="false" checked="false" clickable="{str(clickable).lower()}" enabled="true" focusable="{str(clickable).lower()}" '
             f'focused="{str(focused).lower()}" scrollable="false" long-clickable="false" password="false" selected="false" '
             f'hint="{esc(hint)}" bounds="{b}"')
    return f"<node {attrs}>{children}</node>" if children else f"<node {attrs} />"


def esc(s):
    return s.replace("&", "&amp;").replace('"', "&quot;").replace("<", "&lt;").replace(">", "&gt;")


def elements(state):
    """(kind, label, bounds) of everything tappable on the current screen."""
    if state["app"] == LAUNCHER:
        out = []
        for i, (pkg, label) in enumerate(PACKAGES.items()):
            x0 = 60 + (i % 4) * 250
            out.append(("app:" + pkg, label, (x0, 1700, x0 + 200, 1900)))
        return out
    if state["app"] == GROCERIES:
        n = len(state["items"])
        return ([("item", it, (60, 400 + k * 140, 1020, 520 + k * 140)) for k, it in enumerate(state["items"])]
                + [("field", "New item", (60, 520 + n * 140, 760, 660 + n * 140)),
                   ("add", "Add", (790, 520 + n * 140, 1020, 660 + n * 140)),
                   ("clear", "Clear list", (60, 2100, 1020, 2240))])
    return [("label", PACKAGES.get(state["app"], state["app"]) + " is loading…", (60, 300, 1020, 420))]


def hierarchy(state):
    pkg = state["app"]
    kids = []
    for kind, label, b in elements(state):
        if kind.startswith("app:"):
            kids.append(node(text=label, desc=label, pkg=pkg, bounds=b, clickable=True, cls="android.widget.TextView"))
        elif kind == "item":
            kids.append(node(text=label, rid=f"{GROCERIES}:id/item", pkg=pkg, bounds=b))
        elif kind == "field":
            kids.append(node(text=state["field"], rid=f"{GROCERIES}:id/new_item", cls="android.widget.EditText", pkg=pkg, bounds=b,
                             clickable=True, focused=state["focused"], hint="New item"))
        elif kind in ("add", "clear"):
            kids.append(node(text=label, rid=f"{GROCERIES}:id/{kind}_button", cls="android.widget.Button", pkg=pkg, bounds=b, clickable=True))
        else:
            kids.append(node(text=label, pkg=pkg, bounds=b))
    if pkg == GROCERIES:
        kids.insert(0, node(text="Shopping list", rid=f"{GROCERIES}:id/title", pkg=pkg, bounds=(60, 200, 1020, 320)))
    clock = node(text="20:14", rid="com.android.systemui:id/clock", pkg="com.android.systemui", bounds=(40, 10, 160, 90))
    root = node(cls="android.widget.FrameLayout", pkg=pkg, bounds=(0, 0) + SIZE, children="".join(kids))
    bar = node(cls="android.widget.FrameLayout", pkg="com.android.systemui", bounds=(0, 0, SIZE[0], 98), children=clock)
    return ("<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation=\"0\">" + root + bar
            + "</hierarchy>\nUI hierchary dumped to: /dev/tty\n")


def png(state):
    """A grey screen with darker boxes where the elements are; enough to be a real PNG."""
    w, h = SIZE
    rows = []
    boxes = [b for _, _, b in elements(state)]
    for y in range(h):
        line = bytearray([0]) + bytearray([235]) * w
        for x0, y0, x1, y1 in boxes:
            if y0 <= y < y1:
                line[1 + x0:1 + x1] = bytes([120]) * (x1 - x0)
        rows.append(bytes(line))
    raw = zlib.compress(b"".join(rows), 6)

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 0, 0, 0, 0)) + chunk(b"IDAT", raw) + chunk(b"IEND", b"")


class Phone:
    def __init__(self, root: Path):
        self.root = root
        self.path = root / "phone.json"
        self.state = json.loads(self.path.read_text()) if self.path.exists() else initial()

    def save(self):
        self.path.write_text(json.dumps(self.state))

    def write(self, action, **fields):
        with (self.root / "state.jsonl").open("a") as f:
            f.write(json.dumps({"server": "phone", "action": action, **fields}) + "\n")

    def tap(self, x, y):
        for kind, label, (x0, y0, x1, y1) in elements(self.state):
            if x0 <= x < x1 and y0 <= y < y1:
                self.state["focused"] = kind == "field"
                if kind.startswith("app:"):
                    self.launch(kind[4:])
                elif kind == "add":
                    self.add()
                elif kind == "clear":
                    self.state["items"] = []
                    self.write("grocery_clear")
                return
        self.state["focused"] = False

    def add(self):
        item = self.state["field"].strip()
        if item:
            self.state["items"].append(item)
            self.state["field"] = ""
            self.write("grocery_add", item=item)

    def launch(self, pkg):
        self.state.update(app=pkg, focused=False)

    def key(self, code):
        if code in ("KEYCODE_HOME", "KEYCODE_BACK", "3", "4"):
            self.state.update(app=LAUNCHER, focused=False)
        elif code in ("KEYCODE_ENTER", "66") and self.state["focused"]:
            self.add()
        elif code in ("KEYCODE_DEL", "67") and self.state["focused"]:
            self.state["field"] = self.state["field"][:-1]

    def text(self, t):
        if self.state["app"] == GROCERIES and self.state["focused"]:
            self.state["field"] += t.replace("%s", " ")

    def one(self, cmd, stdin):
        """One simple shell command; returns its stdout."""
        cmd = cmd.strip()
        words = cmd.split()
        if not words or words[0] in ("sleep", "wait"):
            return ""
        if cmd.startswith("getprop ro.build.version.release"):
            return "14\n"
        if cmd.startswith("wm size"):
            return f"Physical size: {SIZE[0]}x{SIZE[1]}\n"
        if cmd.startswith("wm dismiss-keyguard"):
            return ""
        if cmd.startswith("dumpsys window"):
            return f"  mCurrentFocus=Window{{4f1c2a u0 {self.state['app']}/{self.state['app']}.MainActivity}}\n"
        if cmd.startswith("dumpsys power"):
            return "  mWakefulness=Awake\n"
        if words[:2] == ["input", "tap"] and len(words) >= 4:
            self.tap(int(float(words[2])), int(float(words[3])))
            return ""
        if words[:2] == ["input", "swipe"]:
            return ""
        if words[:2] == ["input", "keyevent"]:
            for code in words[2:]:
                self.key(code)
            return ""
        if words[:2] == ["input", "text"]:
            self.text(cmd.split(None, 2)[2].strip("'\"") if len(words) > 2 else "")
            return ""
        if words[:3] == ["pm", "list", "packages"]:
            pk = list(PACKAGES) + ([] if "-3" in words else [LAUNCHER, "com.android.systemui", "com.android.settings"])
            return "".join(f"package:{p}\n" for p in pk)
        if words[:2] == ["monkey", "-p"] and len(words) > 2:
            pkg = words[2].strip("'")
            if pkg not in PACKAGES:
                return "** No activities found to run, monkey aborted.\n"
            self.launch(pkg)
            return "Events injected: 1\n"
        if words[:2] == ["am", "force-stop"]:
            if self.state["app"] == words[2].strip("'"):
                self.state.update(app=LAUNCHER, focused=False)
            return ""
        if words[:2] == ["am", "start"]:
            return "Starting: Intent { act=android.intent.action.VIEW }\nStatus: ok\n"
        return f"/system/bin/sh: {words[0]}: inaccessible or not found\n"

    def shell(self, cmd, stdin):
        if cmd.startswith("while IFS= read -r l"):
            for line in stdin.decode().splitlines():
                if line == "E":
                    self.key("KEYCODE_ENTER")
                elif line.startswith("T"):
                    self.text(line[1:])
            return ""
        out = []
        # Split "a & sleep 0.1; b; wait" and "x | tail -n1" into the parts that matter.
        for part in cmd.replace("2>&1", "").replace("&&", ";").replace("&", ";").split(";"):
            out.append(self.one(part.split("|")[0], stdin))
        return "".join(out)


def main(argv):
    root = Path(argv[0])
    args = argv[1:]
    stdin = b"" if sys.stdin is None or sys.stdin.isatty() else sys.stdin.buffer.read()
    with (root / "phone.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        with (root / "adb.jsonl").open("a") as log:
            log.write(json.dumps({"argv": args, "stdin": stdin.decode(errors="replace")}) + "\n")
        if args[:1] == ["devices"]:
            sys.stdout.write(f"List of devices attached\n{SERIAL}       device usb:3-3 product:shiba model:Pixel_8 device:shiba transport_id:1\n\n")
            return 0
        if args[:1] == ["start-server"] or args[:1] == ["version"]:
            return 0
        if len(args) < 3 or args[0] != "-s":
            sys.stderr.write("adb: usage error\n")
            return 1
        if args[1] != SERIAL:
            sys.stderr.write(f"adb: device '{args[1]}' not found\n")
            return 1
        phone = Phone(root)
        verb, rest = args[2], args[3:]
        if verb == "shell":
            sys.stdout.write(phone.shell(" ".join(rest), stdin))
        elif verb == "exec-out":
            cmd = " ".join(rest)
            if cmd.startswith("uiautomator dump"):
                sys.stdout.write(hierarchy(phone.state))
            elif cmd.startswith("screencap"):
                sys.stdout.flush()
                sys.stdout.buffer.write(png(phone.state))
            else:
                sys.stdout.write(phone.shell(cmd, stdin))
        elif verb == "install":
            sys.stdout.write("Success\n")
        else:
            sys.stderr.write(f"adb: unsupported command {verb}\n")
            return 1
        phone.save()
    return 0


def install(bin_dir: Path, root: Path, python: str):
    """Write bin_dir/adb, bound to this run's directory."""
    bin_dir.mkdir(parents=True, exist_ok=True)
    adb = bin_dir / "adb"
    adb.write_text(f"#!/bin/sh\nexec {python} {Path(__file__).resolve()} {root} \"$@\"\n")
    adb.chmod(0o755)
    return adb


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

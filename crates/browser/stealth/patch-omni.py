#!/usr/bin/env python3
"""Patch a Firefox omni.ja so the remote agent's runtime start honors
BRUH_AGENT_PORT (0 = atomic allocation). Firefox's omni.ja is a central-
directory-first zip; unzip/zip handle that layout, so the patch is applied to
an extracted tree and repacked with plain zip."""

import os
import shutil
import subprocess
import sys
import tempfile

TARGET = "chrome/remote/content/components/RemoteAgent.sys.mjs"
OLD = "    const { isBrowserAutomation = true } = options;"
NEW = """    const { isBrowserAutomation = true } = options;
    // bruh: an environment-chosen port (0 = atomic allocation).
    const bruhPort = Services.env.get("BRUH_AGENT_PORT");
    if (bruhPort !== null && bruhPort !== "" && Number.isInteger(Number(bruhPort))) {
      this.#port = Number(bruhPort);
    }
"""


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: patch-omni.py <path to omni.ja>", file=sys.stderr)
        return 2
    path = os.path.abspath(sys.argv[1])
    if not os.path.isfile(path):
        print(f"{path}: not a file", file=sys.stderr)
        return 2
    tmp = tempfile.mkdtemp(prefix="omni-patch-")
    try:
        # unzip exits 2 on omni.ja's central-directory-first layout even when
        # every entry was extracted; the target file is the real check.
        subprocess.run(["unzip", "-q", "-o", path, "-d", tmp])
        target = os.path.join(tmp, TARGET)
        if not os.path.isfile(target):
            print(f"{TARGET}: not present in the extraction of {path}", file=sys.stderr)
            return 1
        source = open(target, encoding="utf-8").read()
        if source.count(OLD) != 1:
            print(f"{TARGET}: expected exactly one match for the insertion point, found {source.count(OLD)}", file=sys.stderr)
            return 1
        open(target, "w", encoding="utf-8").write(source.replace(OLD, NEW))
        out = path + ".new"
        subprocess.run(["zip", "-q", "-r", "-9", out, "."], cwd=tmp, check=True)
        os.replace(out, path)
        print(f"patched {path}")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())

"""Offline regression for building a baseline pin before the checkout."""

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


# Stand in for Docker/Cargo; mounted sources share the same in-container
# path. Reuse an artifact if the mounted source is older, like Cargo does.
DOCKER = """#!/bin/sh
set -eu
for arg in "$@"; do
    case "$arg" in
        *:/src:ro) src=${arg%:/src:ro} ;;
        *:/target) target=${arg%:/target} ;;
    esac
done
out=$target/release/bruh
mkdir -p "$(dirname "$out")"
if [ ! -f "$out" ] || [ "$src/src/main.rs" -nt "$out" ]; then
    cp "$src/src/main.rs" "$out"
fi
cp "${FORCE_BINARY:-$out}" "$out.stripped"
"""


class BenchmarkBuildTest(unittest.TestCase):
    def test_baseline_then_checkout(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            bench = repo / "bench"
            bench.mkdir(parents=True)
            build = bench / "build.sh"
            shutil.copyfile(Path(__file__).with_name("build.sh"), build)
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            for name, body in [("docker", DOCKER), ("file", "#!/bin/sh\necho static\n")]:
                file = bin_dir / name
                file.write_text(body)
                file.chmod(0o755)
            env = {**os.environ, "PATH": f"{bin_dir}:{os.environ['PATH']}"}
            for key in ("BRUH_BUILD_REV", "BRUH_BUILD_PIN_ONLY", "BRUH_BUILD_EXTRAS", "BRUH_BUILD_PROFILE"):
                env.pop(key, None)

            def git(*args):
                return subprocess.check_output(["git", "-C", repo, *args], env=env, text=True).strip()

            git("init", "-q")
            git("config", "user.name", "Fixture")
            git("config", "user.email", "fixture@example.invalid")
            git("config", "commit.gpgsign", "false")
            git("config", "core.hooksPath", "/dev/null")
            git("config", "core.autocrlf", "false")
            (repo / ".gitignore").write_text("/bench/.cache/\n/bench/dist/\n")
            source = repo / "src/main.rs"
            source.parent.mkdir()
            source.write_text("baseline\n")
            git("add", ".")
            git("commit", "-qm", "Baseline")
            baseline = git("rev-parse", "HEAD")
            source.write_text("checkout\n")
            git("commit", "-qam", "Checkout")
            checkout = git("rev-parse", "HEAD")
            # The checkout predates the baseline export, even on coarse filesystems.
            os.utime(source, (1_700_000_000, 1_700_000_000))

            def run(**settings):
                return subprocess.run(["sh", build], env={**env, **settings}, capture_output=True, text=True)

            pin = run(BRUH_BUILD_REV=baseline, BRUH_BUILD_PIN_ONLY="1")
            self.assertEqual(pin.returncode, 0, pin.stderr)
            dist = bench / "dist"
            pinned = dist / f"bruh-{baseline[:8]}"
            self.assertEqual(pinned.read_text(), "baseline\n")
            current = run()
            self.assertEqual(current.returncode, 0, current.stderr)
            self.assertEqual((dist / "bruh").read_text(), "checkout\n")
            self.assertEqual(json.loads((dist / "bruh.json").read_text())["commit"], checkout)
            self.assertEqual(pinned.read_text(), "baseline\n")
            stale = run(FORCE_BINARY=str(pinned))
            self.assertNotEqual(stale.returncode, 0)
            self.assertIn("byte-identical", stale.stderr)
            self.assertEqual((dist / "bruh").read_text(), "checkout\n")

            # CI and integration tests aren't inputs to cargo build --bin bruh.
            for path in (".github/workflows/ci.yml", "crates/cli/tests/fixture.rs", "proofs/example.lean", "scripts/check.sh"):
                file = repo / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text("not compiled into bruh\n")
            git("add", ".")
            git("commit", "-qm", "Non-binary changes")
            metadata_only = run()
            self.assertEqual(metadata_only.returncode, 0, metadata_only.stderr)
            self.assertEqual((dist / "bruh").read_text(), "checkout\n")
            self.assertEqual(json.loads((dist / "bruh.json").read_text())["commit"], git("rev-parse", "HEAD"))

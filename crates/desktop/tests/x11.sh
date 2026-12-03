#!/bin/sh
# Run the X11 live test against a real X server, in a container.
#
# This host is Wayland and has no xdotool, so the X backend would otherwise be
# the one part of this crate that ships untested — "it works in the benchmark
# guest, probably". A container with Xvfb, a window manager and xev is a real X
# session with a real window: the same test that would run on a workstation.
#
# The test binary is built on the host and mounted in, so the container image
# must have a compatible libc. Debian trixie matches this host; override with
# BRUH_X11_IMAGE if yours differs.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
IMAGE=${BRUH_X11_IMAGE:-debian:trixie-slim}

# Built on the host: the container has no toolchain and does not need one.
echo "building the test binary" >&2
binary=$(cd "$root" && cargo test -p bruh-desktop --test x11 --no-run --message-format=json 2>/dev/null \
	| python3 -c '
import json, sys
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "x11" and m.get("executable"):
        print(m["executable"])
')
[ -n "$binary" ] || { echo "could not find the built test binary" >&2; exit 1; }
echo "built $binary" >&2

# A window manager matters: without one, xev's window has no border and no
# focus, and `windowactivate` has nothing to talk to — which would make the
# typing half of the test pass for the wrong reason.
docker run --rm \
	-v "$binary:/test:ro" \
	-e DISPLAY=:99 \
	-e BRUH_X11_STRICT=1 \
	"$IMAGE" sh -c '
		set -e
		apt-get update -qq >/dev/null
		DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
			xvfb x11-utils x11-xserver-utils xdotool imagemagick openbox >/dev/null
		Xvfb :99 -screen 0 1280x800x24 >/dev/null 2>&1 &
		for i in $(seq 50); do xdpyinfo >/dev/null 2>&1 && break; sleep 0.2; done
		openbox >/dev/null 2>&1 &
		sleep 1
		exec /test --ignored --test-threads=1 --nocapture
	'

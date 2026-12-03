#!/bin/sh
# Build the bruh binary that runs inside an OSWorld guest.
#
# Not the musl one `bench/build.sh` makes. That one is static because a
# Terminal-Bench task image can carry any libc, so depending on none is the
# only safe choice.
#
# An OSWorld guest is not an arbitrary image — it is one known Ubuntu. So build
# against a glibc *older* than the guest's and link dynamically: bullseye's 2.31
# runs on Ubuntu 20.04 and 22.04 alike, because glibc is backwards compatible in
# the direction that matters.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out=$here/dist
cache=$here/.cache

mkdir -p "$out" "$cache/target" "$cache/cargo"

# Pinned: a floating tag means a rebuilt binary is a different compiler against
# the same commit, and the numbers in runs/ stop being reproducible.
IMAGE=${BRUH_GUEST_IMAGE:-rust:1.98-slim-bullseye}

docker run --rm \
	-v "$root:/src:ro" \
	-v "$cache/target:/target" \
	-v "$cache/cargo:/cargo" \
	-w /src \
	-e CARGO_TARGET_DIR=/target \
	-e CARGO_HOME=/cargo \
	"$IMAGE" sh -c "
		apt-get update -qq >/dev/null &&
		apt-get install -y -qq --no-install-recommends \
			pkg-config libdbus-1-dev libssl-dev >/dev/null &&
		cargo build --release --locked --bin bruh &&
		chown -R $(id -u):$(id -g) /target /cargo
	"

cp "$cache/target/release/bruh" "$out/bruh"

# What it needs from the guest, stated rather than assumed. A version here that
# the guest does not have is a binary that dies before its first tool call.
needs=$(objdump -T "$out/bruh" 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1 || true)
echo "$out/bruh (needs at most ${needs:-unknown})" >&2
echo "$out/bruh"

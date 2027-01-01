#!/bin/sh
# Build the static Linux release binary of bruh for this machine's architecture.
#
#   scripts/release/build-linux.sh <source dir> <output dir>
#
# Built in a pinned Alpine Rust image and linked against Alpine's musl, not the
# copy rustup bundles: the bundled one predates renameat2, which the browser
# crate calls through libc. OpenSSL and the unwinder are linked statically too,
# so the binary runs on any Linux of its architecture with no libc of its own.
# bench/build.sh builds the same way for the benchmark containers.
#
# BRUH_BUILD_COMMIT is compiled in (`bruh --version` shows it); default: the
# source's git HEAD. Needs Docker.
#
# For CI's cache only; release.yml sets none of them, so a release builds from nothing:
# BRUH_BUILD_TARGET_DIR keeps cargo's target directory there instead of in a
# temporary one, and BRUH_BUILD_CARGO_REGISTRY and BRUH_BUILD_CARGO_GIT are mounted
# as the image's cargo registry (downloaded crates) and git directory (the git
# dependencies, some 440 MB with openai/codex). CI's static job builds only this
# cached way; the uncached path is what a release takes.
set -eu

src=$(cd "$1" && pwd)
out=$2
mkdir -p "$out"
out=$(cd "$out" && pwd)
image=${BRUH_BUILD_IMAGE:-rust:1.99.1-alpine}
commit=${BRUH_BUILD_COMMIT:-$(git -C "$src" rev-parse HEAD 2>/dev/null || true)}
if [ -n "${BRUH_BUILD_TARGET_DIR:-}" ]; then
	mkdir -p "$BRUH_BUILD_TARGET_DIR"
	target=$(cd "$BRUH_BUILD_TARGET_DIR" && pwd)
else
	target=$(mktemp -d)
	trap 'rm -rf "$target"' EXIT
fi
registry=
set --
if [ -n "${BRUH_BUILD_CARGO_REGISTRY:-}" ]; then
	mkdir -p "$BRUH_BUILD_CARGO_REGISTRY"
	registry=$(cd "$BRUH_BUILD_CARGO_REGISTRY" && pwd)
	set -- -v "$registry:/usr/local/cargo/registry"
fi
git=
if [ -n "${BRUH_BUILD_CARGO_GIT:-}" ]; then
	mkdir -p "$BRUH_BUILD_CARGO_GIT"
	git=$(cd "$BRUH_BUILD_CARGO_GIT" && pwd)
	set -- "$@" -v "$git:/usr/local/cargo/git"
fi

docker run --rm \
	-v "$src:/src:ro" \
	-v "$target:/target" \
	"$@" \
	-v "$out:/out" \
	-w /src \
	-e CARGO_TARGET_DIR=/target \
	-e OPENSSL_STATIC=1 \
	-e RUSTFLAGS="-C link-self-contained=no" \
	-e BRUH_BUILD_COMMIT="$commit" \
	"$image" sh -euc "
		apk add --no-cache musl-dev openssl-dev openssl-libs-static llvm-libunwind-static pkgconf perl make cmake g++ linux-headers >/dev/null
		cargo build --release --locked --bin bruh
		strip -o /out/bruh /target/release/bruh
		chown -R $(id -u):$(id -g) /out/bruh /target
		[ -z '$registry' ] || chown -R $(id -u):$(id -g) /usr/local/cargo/registry
		[ -z '$git' ] || chown -R $(id -u):$(id -g) /usr/local/cargo/git
	"

case "$(file -b "$out/bruh")" in
*static*) ;;
*) echo "build-linux.sh: $out/bruh is not statically linked" >&2; exit 1 ;;
esac
echo "$out/bruh"

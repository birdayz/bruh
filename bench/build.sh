#!/bin/sh
# Build the binary the Harbor adapter uploads into a task container.
#
# Statically linked against musl, because a Terminal-Bench task image is under
# no obligation to carry a libc this was built against — the images range from
# alpine to whatever a task author needed. Built in a container rather than on
# the host so the artifact does not depend on which toolchain the host happens
# to have installed, and so `cargo build` for development is untouched.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out=$root/bench/dist
cache=$root/bench/.cache

mkdir -p "$out" "$cache/cargo"

# One build at a time: builds of the same kind share a target directory,
# and a second build could replace an artifact before it is copied out.
# Take the lock before exporting a revision so its files are newer than any
# earlier pin that used the revision cache.
exec 9>"$cache/build.lock"
flock 9

# BRUH_BUILD_REV=<commit> builds that commit, exported clean, instead of the
# working tree: a baseline for an A/B, or HEAD while someone has uncommitted
# work in the checkout that a benchmark binary should not carry.
src=$root
target=$cache/target-checkout
if [ -n "${BRUH_BUILD_REV:-}" ]; then
	rev=$(git -C "$root" rev-parse --verify "$BRUH_BUILD_REV^{commit}")
	src=$(mktemp -d)
	trap 'rm -rf "$src"' EXIT
	# Cargo uses mtimes for rebuilds; never reuse this cache for a checkout
	# whose files can be older than a just-exported pin. The separate target
	# also preserves incremental checkout builds. Stamp each export fresh
	# so pins of different revisions rebuild within the pin cache.
	target=$cache/target-revision
	git -C "$root" archive "$rev" | tar -x -m -C "$src"
fi

# What this binary is built from, recorded before the build reads the tree.
# bench/tbench.py refuses to run a binary whose record does not match the
# checkout, so a result can always be traced to the source that produced it.
# The diff hash must stay byte-for-byte what tbench.py computes. bench/ is
# left out: nothing under it is compiled into the binary.
commit=${rev:-$(git -C "$root" rev-parse HEAD)}
if [ -z "${rev:-}" ] && [ -n "$(git -C "$root" status --porcelain --untracked-files=no -- . ':!bench')" ]; then
	dirty=true
	diff_sha256="\"$(git -C "$root" diff HEAD -- . ':!bench' | sha256sum | cut -c1-16)\""
else
	dirty=false
	diff_sha256=null
fi

# Linked against Alpine's musl rather than the copy rustup bundles: the bundled
# one predates renameat2, which the browser crate calls through libc. Std's unwinder then comes from Alpine too (llvm-libunwind),
# and OpenSSL is linked statically for the same no-libc reason.
#
# Pinned, because a floating tag means the numbers in bench/runs cannot be
# reproduced: `rust:alpine` moves, and a rebuilt binary is then a different
# compiler against the same commit. Bump it deliberately and re-run the sweep.
IMAGE=${BRUH_BUILD_IMAGE:-rust:1.99.1-alpine}

# BRUH_BUILD_EXTRAS=<path to a bruh-extras checkout> builds that workspace's
# binary instead: the public crates at the source above plus the private
# provider plugins (codex, claude-subscription, ...), for arms that use a
# subscription provider. Its committed HEAD is exported next to the source, as
# the sibling directory its path dependencies (../bruh) expect.
EXTRAS=${BRUH_BUILD_EXTRAS:-}

# BRUH_BUILD_PROFILE=dev builds unoptimized (the QuickJS engine and image
# crates stay optimized, see Cargo.toml): an incremental rebuild after a prompt
# or runtime change takes a minute instead of several, for quick iterations.
# Sweeps that report numbers use the default, release.
PROFILE=${BRUH_BUILD_PROFILE:-release}
case "$PROFILE" in
	release) PROFILE_DIR=release ;;
	dev) PROFILE_DIR=debug ;;
	*) echo "bench/build.sh: BRUH_BUILD_PROFILE must be release or dev" >&2; exit 1 ;;
esac

if [ -n "$EXTRAS" ]; then
	extras_commit=$(git -C "$EXTRAS" rev-parse HEAD)
	work=$(mktemp -d)
	trap 'rm -rf "$work" ${rev:+"$src"}' EXIT
	mkdir -p "$work/bruh-extras"
	git -C "$EXTRAS" archive HEAD | tar -x -m -C "$work/bruh-extras"
	mount_args="-v $src:/w/bruh:ro -v $work/bruh-extras:/w/bruh-extras -w /w/bruh-extras"
	# The extras lock pins the public crates' dependencies as of its commit;
	# a newer public source may need it updated, so it is not --locked.
	locked=""
else
	extras_commit=""
	mount_args="-v $src:/src:ro -w /src"
	locked="--locked"
fi
# Pins of the extended binary are kept apart from the public binary's.
pin_suffix=${EXTRAS:+-x}

mkdir -p "$target"

# shellcheck disable=SC2086
docker run --rm \
	$mount_args \
	-v "$target:/target" \
	-v "$cache/cargo:/cargo" \
	-e CARGO_TARGET_DIR=/target \
	-e CARGO_HOME=/cargo \
	${CARGO_BUILD_JOBS:+-e CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS} \
	-e OPENSSL_STATIC=1 \
	-e RUSTFLAGS="-C link-self-contained=no" \
	"$IMAGE" sh -c "
		apk add --no-cache musl-dev openssl-dev openssl-libs-static llvm-libunwind-static pkgconf perl make cmake g++ linux-headers >/dev/null &&
		cargo build --profile $PROFILE $locked --bin bruh &&
		strip -o /target/$PROFILE_DIR/bruh.stripped /target/$PROFILE_DIR/bruh &&
		chown -R $(id -u):$(id -g) /target /cargo
	"

# Stripped: it is uploaded into every trial's container.
# BRUH_BUILD_PIN_ONLY=1 writes only bench/dist/bruh-<commit>, leaving
# bench/dist/bruh to whatever sweep is uploading it right now.
# A build identical to another commit's pin is stale, unless nothing
# compiled differs between the two commits: refuse it rather than mislabel it.
check_unique() {
	new_sum=$(sha256sum "$target/$PROFILE_DIR/bruh.stripped" | cut -d' ' -f1)
	for other in "$out"/bruh-????????"$pin_suffix"; do
		[ -f "$other" ] || continue
		other_short=${other##*/bruh-}
		[ "$other_short" = "$1" ] && continue
		[ "$(sha256sum "$other" | cut -d' ' -f1)" = "$new_sum" ] || continue
		other_rev=$(git -C "$root" rev-parse -q --verify "${other_short%$pin_suffix}^{commit}" 2>/dev/null) || continue
		if ! git -C "$root" diff --quiet "$other_rev" "$commit" -- \
			Cargo.toml Cargo.lock src crates third_party \
			':(exclude,glob)crates/*/tests/**' ':(exclude,glob)crates/*/examples/**' ':!*.md'; then
			echo "bench/build.sh: the build of $1 is byte-identical to bench/dist/bruh-$other_short, though compiled sources differ: a stale build" >&2
			exit 1
		fi
	done
}

if [ "$dirty" = false ]; then
	short=$(printf %s "$commit" | cut -c1-8)
	check_unique "$short$pin_suffix"
fi

if [ "${BRUH_BUILD_PIN_ONLY:-0}" = 1 ] && [ "$dirty" = false ]; then
	cp "$target/$PROFILE_DIR/bruh.stripped" "$out/bruh-$short$pin_suffix.tmp" && mv "$out/bruh-$short$pin_suffix.tmp" "$out/bruh-$short$pin_suffix"
	printf '{"commit": "%s", "dirty": false, "diff_sha256": null, "image": "%s", "profile": "%s", "extras": "%s", "built": "%s"}\n' \
		"$commit" "$IMAGE" "$PROFILE" "$extras_commit" "$(date -Iseconds)" >"$out/bruh-$short$pin_suffix.json"
	echo "$out/bruh-$short$pin_suffix"
	exit 0
fi
cp "$target/$PROFILE_DIR/bruh.stripped" "$out/bruh"
printf '{"commit": "%s", "dirty": %s, "diff_sha256": %s, "image": "%s", "profile": "%s", "extras": "%s", "built": "%s"}\n' \
	"$commit" "$dirty" "$diff_sha256" "$IMAGE" "$PROFILE" "$extras_commit" "$(date -Iseconds)" >"$out/bruh.json"
# A clean build is also kept under its commit, so an arm can pin it
# (`binary = "bench/dist/bruh-<commit>"`) while later builds replace bruh.
if [ "$dirty" = false ]; then
	cp "$out/bruh" "$out/bruh-$short$pin_suffix.tmp" && mv "$out/bruh-$short$pin_suffix.tmp" "$out/bruh-$short$pin_suffix"
	cp "$out/bruh.json" "$out/bruh-$short$pin_suffix.json"
fi

# A dynamically linked binary here is a silent failure later: it installs fine
# and dies on the first task whose image has a different libc.
case "$(file -b "$out/bruh")" in
*static*) ;;
*) echo "bench/build.sh: $out/bruh is not statically linked" >&2; exit 1 ;;
esac

echo "$out/bruh"

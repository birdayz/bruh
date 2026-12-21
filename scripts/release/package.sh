#!/bin/sh
# Package one release archive: bruh_<tag>_<os>_<arch>.tar.gz, flat, with the
# binary, LICENSE, README.md and the bundled skills (skills/<name>/...).
#
#   scripts/release/package.sh <binary> <tag> <os> <arch> <output dir>
#
# The layout is what packaging/install.sh and the AUR templates expect; change
# them together.
set -eu

bin=$1 tag=$2 os=$3 arch=$4 out=$5
root=$(cd "$(dirname "$0")/../.." && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

cp "$bin" "$stage/bruh"
chmod 755 "$stage/bruh"
cp "$root/LICENSE" "$root/README.md" "$stage/"
cp -R "$root/skills" "$stage/skills"
mkdir -p "$out"
name="bruh_${tag}_${os}_${arch}.tar.gz"
# Reproducible: fixed order, owner and modification time.
tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mtime='@0' -czf "$out/$name" \
	bruh LICENSE README.md skills 2>/dev/null \
	|| tar -C "$stage" -czf "$out/$name" bruh LICENSE README.md skills
echo "$out/$name"

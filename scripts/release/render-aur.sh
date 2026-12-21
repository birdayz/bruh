#!/bin/sh
# Render packaging/aur/bruh-bin.PKGBUILD.in for a release, from its SHA256SUMS.
#
#   scripts/release/render-aur.sh v0.1.0 dist/SHA256SUMS > bruh-bin.PKGBUILD
set -eu
tag=$1 sums=$2
root=$(cd "$(dirname "$0")/../.." && pwd)
sum() {
	s=$(awk -v n="bruh_${tag}_$1.tar.gz" '$2 == n || $2 == "*" n { print $1 }' "$sums")
	[ -n "$s" ] || { echo "render-aur.sh: $sums has no bruh_${tag}_$1.tar.gz" >&2; exit 1; }
	printf %s "$s"
}
amd64=$(sum linux_amd64)
arm64=$(sum linux_arm64)
# pkgver may not contain '-': a pre-release 0.2.0-rc.1 becomes 0.2.0rc.1 (sorts before 0.2.0).
pkgver=$(printf %s "${tag#v}" | tr -d -)
sed -e "s/@PKGVER@/$pkgver/" -e "s/@TAG@/$tag/" \
	-e "s/@SHA256_LINUX_AMD64@/$amd64/" -e "s/@SHA256_LINUX_ARM64@/$arm64/" \
	"$root/packaging/aur/bruh-bin.PKGBUILD.in"

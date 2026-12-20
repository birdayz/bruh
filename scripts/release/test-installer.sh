#!/bin/sh
# Install a locally packaged release with packaging/install.sh, check it, and
# uninstall it again. No network: the release files come from a directory.
#
#   scripts/release/test-installer.sh [binary]
#
# Without a binary a stand-in script is packaged, so this runs anywhere.
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tag=v0.0.0-test
case "$(uname -s)" in Linux) os=linux ;; Darwin) os=darwin ;; *) echo "unsupported OS" >&2; exit 1 ;; esac
case "$(uname -m)" in x86_64 | amd64) arch=amd64 ;; aarch64 | arm64) arch=arm64 ;; esac
if [ "$os" = darwin ]; then arch=universal; fi

bin=${1:-}
if [ -z "$bin" ]; then
	bin="$work/fake-bruh"
	printf '#!/bin/sh\necho "bruh 0.0.0-test"\n' > "$bin"
	chmod 755 "$bin"
fi
"$root/scripts/release/package.sh" "$bin" "$tag" "$os" "$arch" "$work/release" >/dev/null
(cd "$work/release" && if command -v sha256sum >/dev/null; then sha256sum ./*.tar.gz; else shasum -a 256 ./*.tar.gz; fi \
	| sed 's#  \./#  #' > SHA256SUMS)

home="$work/home"
mkdir -p "$home"
HOME="$home" BRUH_BASE_URL="file://$work/release" sh "$root/packaging/install.sh" --version "$tag" --install-dir "$home/bin"
"$home/bin/bruh" --version
for s in "$root"/skills/*/; do
	[ -f "$home/.bruh/skills/$(basename "$s")/SKILL.md" ] || { echo "skill $(basename "$s") missing" >&2; exit 1; }
done

# A tampered archive must be refused.
printf 'x' >> "$work/release/bruh_${tag}_${os}_${arch}.tar.gz"
if HOME="$home" BRUH_BASE_URL="file://$work/release" sh "$root/packaging/install.sh" --version "$tag" --install-dir "$home/bin2" 2>/dev/null; then
	echo "a tampered archive was installed" >&2
	exit 1
fi

HOME="$home" sh "$root/packaging/install.sh" --uninstall --install-dir "$home/bin"
[ ! -e "$home/bin/bruh" ] || { echo "uninstall left bruh behind" >&2; exit 1; }
echo "installer test: ok"

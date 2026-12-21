#!/bin/sh
# Print the CHANGELOG.md section of one version (without its heading).
#
#   scripts/release/changelog.sh 0.1.0
#
# Fails when the section is missing or empty: a release needs its notes.
set -eu
version=$1
root=$(cd "$(dirname "$0")/../.." && pwd)
notes=$(awk -v v="$version" '
	$0 ~ "^## \\[" v "\\]" { found = 1; next }
	found && /^## / { exit }
	found { print }
' "$root/CHANGELOG.md" | sed -e '/./,$!d')
if [ -z "$(printf %s "$notes" | tr -d '[:space:]')" ]; then
	echo "changelog.sh: CHANGELOG.md has no notes under ## [$version]" >&2
	exit 1
fi
printf '%s\n' "$notes"

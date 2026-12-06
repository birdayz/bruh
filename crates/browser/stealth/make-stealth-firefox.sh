#!/usr/bin/env bash
# Build a user-owned copy of the system Firefox whose remote agent can be
# started at runtime as "not browser automation": navigator.webdriver stays
# natively false and nothing page-visible is injected. Point bruh at the copy
# with BRUH_FIREFOX; bruh marks its launches with BRUH_DYNAMIC_AGENT and the
# autoconfig starts the agent only for those.
#
# Re-run this script after every Firefox update to re-sync the copy and the
# omni.ja patch.
set -euo pipefail
src="${1:-/usr/lib/firefox}"
dest="${2:-$HOME/.local/opt/firefox-stealth}"
here="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"

if [ "$(readlink -f "$src")" = "$(readlink -f "$dest")" ]; then
  echo "source and destination are the same" >&2
  exit 1
fi
[ -x "$src/firefox" ] || { echo "$src/firefox is not a Firefox install" >&2; exit 1; }

rm -rf "$dest.new"
cp -a "$src" "$dest.new"
mkdir -p "$dest.new/defaults/pref"
cp "$here/autoconfig.js" "$dest.new/defaults/pref/autoconfig.js"
cp "$here/firefox.cfg" "$dest.new/firefox.cfg"
python3 "$here/patch-omni.py" "$dest.new/omni.ja"
mv "$dest" "$dest.old" 2>/dev/null || true
mv "$dest.new" "$dest"
rm -rf "$dest.old"
echo "stealth Firefox ready at $dest"

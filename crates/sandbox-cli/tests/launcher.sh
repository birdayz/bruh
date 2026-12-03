#!/bin/sh
# Offline compatibility-launcher regression: no API, mount, SSH or installed binary.
set -eu
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
mkdir "$tmp/bin with spaces"
cp "$root/scripts/bruh-sandbox" "$tmp/bin with spaces/bruh-sandbox"
cat > "$tmp/bin with spaces/bruh" <<'SH'
#!/bin/sh
printf '%s\n' "$@"
exit 7
SH
chmod 755 "$tmp/bin with spaces/bruh" "$tmp/bin with spaces/bruh-sandbox"
status=0
"$tmp/bin with spaces/bruh-sandbox" --host 'ssh://user@host' exec dev -- printf '%s\n' 'literal $HOME | data' '' > "$tmp/actual" || status=$?
[ "$status" = 7 ] || { echo "launcher lost exit code: $status" >&2; exit 1; }
cat > "$tmp/expected" <<'EOF'
sandbox
--host
ssh://user@host
exec
dev
--
printf
%s\n
literal $HOME | data

EOF
diff -u "$tmp/expected" "$tmp/actual"
printf '%s\n' 'compatibility launcher preserves canonical prefix, argv and exit status'

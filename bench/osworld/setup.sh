#!/bin/sh
# Everything OSWorld needs, checked before anything is downloaded.
#
# The order matters: the qcow2 is about 10GB and the container image a few more,
# so every cheap precondition is verified first. Finding out that /dev/kvm is
# unreachable after a twenty-minute download is the failure this avoids.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
vendor=$here/vendor
venv=$here/.venv

say() { printf '%s\n' "$*"; }
die() { printf 'setup: %s\n' "$*" >&2; exit 1; }

# --- preconditions, cheapest first -----------------------------------------

command -v docker >/dev/null || die "no docker. OSWorld's only provider that needs
no hypervisor license runs the guest in a container."
docker version >/dev/null 2>&1 || die "docker is installed but not answering.
Either the daemon is down, or this user is not in the docker group."

command -v uv >/dev/null || die "no uv. https://docs.astral.sh/uv/"

[ -e /dev/kvm ] || die "no /dev/kvm. The guest is a real VM inside the
container; without KVM, qemu emulates and a task that takes two minutes takes
forty. Check that virtualisation is enabled in firmware."

# Group membership is not the question — the container runs as root, and root
# can open a 0660 root:kvm device. What matters is whether a container can.
if ! docker run --rm --device /dev/kvm alpine true >/dev/null 2>&1; then
	die "docker cannot pass /dev/kvm into a container. Try:
	docker run --rm --device /dev/kvm alpine true"
fi
say "kvm      reachable from a container"

# The guest's network is set up with legacy iptables inside the container, which
# needs the ip_tables kernel module. An nftables host does not load it until
# something asks, and the image then falls back to qemu usermode networking —
# which OSWorld surfaces five minutes later as "VM failed to become ready".
#
# Not fatal: the fallback supports port forwarding, the runner turns it on (see
# `usermode_networking_works_too` in run.py), and no root is needed. Loading the
# module is still the faster path, so say so once.
if [ -e /proc/net/ip_tables_names ]; then
	say "network  ip_tables loaded"
else
	say "network  usermode (no ip_tables; slower guest networking)"
	say "         for the faster path: sudo modprobe ip_tables iptable_nat"
fi

# 12G for the archive, 24G for the disk it unpacks to, both present at once
# until the archive is deleted, plus the container image. 45G is the floor, and
# it is the measured one rather than a guess.
free=$(df -BG --output=avail "$here" | tail -1 | tr -dc '0-9')
[ "$free" -ge 45 ] || die "only ${free}G free under $here. The archive is 12G,
the disk image it unpacks to is 24G, and both exist at once before the archive
is removed."
say "disk     ${free}G free"

# --- the parts that take time ----------------------------------------------

if [ -d "$vendor/.git" ]; then
	say "osworld  already cloned"
else
	say "osworld  cloning"
	git clone --depth 1 https://github.com/xlang-ai/OSWorld "$vendor"
fi

# Its own venv, not the repo's: OSWorld pins a large dependency set that has no
# business near anything else.
if [ -d "$venv" ]; then
	say "venv     already built"
else
	say "venv     building"
	uv venv --python 3.11 "$venv"
fi
# requirements.txt only, and deliberately not `pip install -e vendor`: the
# repository's pyproject.toml depends on a path inside one of its own bundled
# agents (mm_agents/surferH/agp_client) that a plain clone does not contain, so
# installing the package fails on a working checkout. Nothing here needs it
# installed — the runner puts vendor/ on sys.path.
say "deps     installing"
VIRTUAL_ENV=$venv uv pip install --quiet -r "$vendor/requirements.txt"

# OSWorld downloads the guest disk into ./docker_vm_data relative to the
# working directory, which is the clone. Point that at a directory beside the
# clone instead: vendor/ is disposable, and re-cloning should not mean waiting
# for 10G again.
mkdir -p "$here/docker_vm_data"
if [ -d "$vendor/docker_vm_data" ] && [ ! -L "$vendor/docker_vm_data" ]; then
	say "vms      moving the existing image out of the clone"
	mv "$vendor/docker_vm_data"/* "$here/docker_vm_data/" 2>/dev/null || true
	rmdir "$vendor/docker_vm_data"
fi
ln -sfn ../docker_vm_data "$vendor/docker_vm_data"

say "image    pulling happysixd/osworld-docker"
docker pull --quiet happysixd/osworld-docker >/dev/null

# The guest disk, fetched here rather than by OSWorld, in parallel ranges.
#
# Three measurements, on this connection, for the same file:
#
#   OSWorld's own downloader      60 KB/s   (after the first few GB)
#   one fresh connection           2 MB/s
#   six connections in parallel   23 MB/s
#
# The CDN throttles per connection. It does not refuse or drop anything, so
# retries alone cannot help — the connection is healthy, just useless. Six
# ranges at once turns twenty hours into five minutes.
#
# Note what curl's own --retry cannot do here: it re-issues the *same* range and
# appends the answer, so one retry duplicates every byte already written. That
# produced an 11G "remainder" for a 6.6G gap the first time this was tried. The
# resume has to recompute the range from what is on disk, so the retry loop is
# in the shell.
vms=$here/docker_vm_data
zip=$vms/Ubuntu.qcow2.zip
url=https://huggingface.co/datasets/xlangai/ubuntu_osworld/resolve/main/Ubuntu.qcow2.zip
total=12273896463
streams=6

fetch_range() {
	# fetch_range <part file> <first byte> <last byte>
	file=$1
	first=$2
	last=$3
	want=$(( last - first + 1 ))
	tries=0
	while :; do
		got=$( [ -f "$file" ] && stat -c %s "$file" || echo 0 )
		[ "$got" -ge "$want" ] && return 0
		tries=$(( tries + 1 ))
		[ "$tries" -gt 200 ] && return 1
		curl --location --silent --show-error \
			--speed-limit 500000 --speed-time 20 \
			--range "$(( first + got ))-$last" "$url" >> "$file" 2>/dev/null || true
	done
}

mkdir -p "$vms"
if [ -f "$vms/Ubuntu.qcow2" ]; then
	say "guest    already unpacked"
else
	have=$( [ -f "$zip" ] && stat -c %s "$zip" || echo 0 )
	if [ "$have" -lt "$total" ]; then
		say "guest    downloading $(( (total - have) / 1024 / 1024 ))M in $streams streams"
		mkdir -p "$vms/.parts"
		chunk=$(( (total - have) / streams ))
		i=0
		while [ "$i" -lt "$streams" ]; do
			first=$(( have + i * chunk ))
			if [ "$i" -eq $(( streams - 1 )) ]; then
				last=$(( total - 1 ))
			else
				last=$(( first + chunk - 1 ))
			fi
			fetch_range "$vms/.parts/p$i" "$first" "$last" &
			i=$(( i + 1 ))
		done
		wait
		i=0
		while [ "$i" -lt "$streams" ]; do
			cat "$vms/.parts/p$i" >> "$zip"
			i=$(( i + 1 ))
		done
		rm -rf "$vms/.parts"
		got=$(stat -c %s "$zip")
		[ "$got" -eq "$total" ] || die "the download came to $got bytes, not $total.
Delete $zip and run this again."
	fi
	say "guest    unpacking"
	# Not `unzip`: the archive is over 4G and not every unzip handles zip64.
	"$venv/bin/python" -c "
import zipfile
with zipfile.ZipFile('$zip') as z:
    z.extractall('$vms')
    print('  contains:', ', '.join(i.filename for i in z.infolist()))
"
	[ -f "$vms/Ubuntu.qcow2" ] || die "the archive did not contain Ubuntu.qcow2,
which is the name OSWorld looks for. Its contents are listed above."
	rm -f "$zip"
fi

say ""
say "Ready."
say "  $here/run.py --tasks small -n 1"

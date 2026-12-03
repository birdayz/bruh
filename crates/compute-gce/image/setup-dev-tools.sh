#!/usr/bin/env bash
# Runs as root inside the temporary builder VM, called by setup-guest.sh --dev-tools. See build-image.sh --profile dev-tools.
set -euo pipefail
trap 'echo "setup-dev-tools.sh: line $LINENO failed: $BASH_COMMAND" >&2' ERR
export DEBIAN_FRONTEND=noninteractive

GO_VERSION=1.27.4
NODE_VERSION=26.13.1
BAZELISK_VERSION=1.30.0
BUN_VERSION=1.4.5
TILT_VERSION=0.37.9
K3D_VERSION=5.9.0
KUBECTL_VERSION=1.37.2
HELM_VERSION=4.3.2

command -v docker >/dev/null || { echo "setup-dev-tools.sh: docker missing; build with --docker" >&2; exit 1; }

DL="$(mktemp -d)"
trap 'rm -rf "$DL"' EXIT
cd "$DL"

fetch() { curl -fsSL --retry 5 --retry-all-errors -o "$2" "$1"; }

# verify FILE SHA256
verify() { echo "$2  $1" | sha256sum -c --quiet -; }

# from_sums SUMS_FILE NAME: the hash listed for NAME
from_sums() { awk -v n="$2" '$2 == n || $2 ~ ("/" n "$") { print $1; exit }' "$1"; }

fetch "https://go.dev/dl/go$GO_VERSION.linux-amd64.tar.gz" go.tgz
fetch "https://go.dev/dl/?mode=json&include=all" go.json
verify go.tgz "$(jq -r --arg f "go$GO_VERSION.linux-amd64.tar.gz" '.[].files[] | select(.filename == $f) | .sha256' go.json)"
rm -rf /usr/local/go
tar -C /usr/local -xzf go.tgz
ln -sf /usr/local/go/bin/go /usr/local/go/bin/gofmt /usr/local/bin/

NODE_TAR="node-v$NODE_VERSION-linux-x64.tar.xz"
fetch "https://nodejs.org/dist/v$NODE_VERSION/$NODE_TAR" node.txz
fetch "https://nodejs.org/dist/v$NODE_VERSION/SHASUMS256.txt" node.sums
verify node.txz "$(from_sums node.sums "$NODE_TAR")"
rm -rf /usr/local/lib/nodejs
install -d /usr/local/lib/nodejs
tar -C /usr/local/lib/nodejs --strip-components=1 -xJf node.txz
ln -sf /usr/local/lib/nodejs/bin/node /usr/local/lib/nodejs/bin/npm /usr/local/lib/nodejs/bin/npx /usr/local/lib/nodejs/bin/corepack /usr/local/bin/

BAZELISK_URL="https://github.com/bazelbuild/bazelisk/releases/download/v$BAZELISK_VERSION/bazelisk-linux-amd64"
fetch "$BAZELISK_URL" bazelisk
fetch "$BAZELISK_URL.sha256" bazelisk.sha
verify bazelisk "$(cut -d' ' -f1 bazelisk.sha)"
install -m 0755 bazelisk /usr/local/bin/bazelisk
ln -sf bazelisk /usr/local/bin/bazel

BUN_URL="https://github.com/oven-sh/bun/releases/download/bun-v$BUN_VERSION"
fetch "$BUN_URL/bun-linux-x64.zip" bun.zip
fetch "$BUN_URL/SHASUMS256.txt" bun.sums
verify bun.zip "$(from_sums bun.sums bun-linux-x64.zip)"
unzip -q -o bun.zip
install -m 0755 bun-linux-x64/bun /usr/local/bin/bun
ln -sf bun /usr/local/bin/bunx

TILT_TAR="tilt.$TILT_VERSION.linux.x86_64.tar.gz"
TILT_URL="https://github.com/tilt-dev/tilt/releases/download/v$TILT_VERSION"
fetch "$TILT_URL/$TILT_TAR" tilt.tgz
fetch "$TILT_URL/checksums.txt" tilt.sums
verify tilt.tgz "$(from_sums tilt.sums "$TILT_TAR")"
tar -xzf tilt.tgz tilt
install -m 0755 tilt /usr/local/bin/tilt

K3D_URL="https://github.com/k3d-io/k3d/releases/download/v$K3D_VERSION"
fetch "$K3D_URL/k3d-linux-amd64" k3d
fetch "$K3D_URL/checksums.txt" k3d.sums
verify k3d "$(from_sums k3d.sums k3d-linux-amd64)"
install -m 0755 k3d /usr/local/bin/k3d

fetch "https://dl.k8s.io/release/v$KUBECTL_VERSION/bin/linux/amd64/kubectl" kubectl
fetch "https://dl.k8s.io/release/v$KUBECTL_VERSION/bin/linux/amd64/kubectl.sha256" kubectl.sha
verify kubectl "$(cut -d' ' -f1 kubectl.sha)"
install -m 0755 kubectl /usr/local/bin/kubectl

HELM_TAR="helm-v$HELM_VERSION-linux-amd64.tar.gz"
fetch "https://get.helm.sh/$HELM_TAR" helm.tgz
fetch "https://get.helm.sh/$HELM_TAR.sha256sum" helm.sums
verify helm.tgz "$(from_sums helm.sums "$HELM_TAR")"
tar -xzf helm.tgz linux-amd64/helm
install -m 0755 linux-amd64/helm /usr/local/bin/helm

printf '%s\n' 'export PATH="$PATH:/usr/local/go/bin"' > /etc/profile.d/bruh-go.sh

printf '%s\n' 'fs.inotify.max_user_instances = 1024' 'fs.inotify.max_user_watches = 1048576' \
    > /etc/sysctl.d/90-bruh-inotify.conf
sysctl -q -p /etc/sysctl.d/90-bruh-inotify.conf

rm -rf /root/.cache /root/go

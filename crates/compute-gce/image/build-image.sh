#!/usr/bin/env bash
# Build the bruh GCE sandbox image: Debian 13 + dev tools + bruh-sandbox-guestd.
#
#   PROJECT=my-project ZONE=europe-west1-b ./build-image.sh [--docker] [--binary PATH]
#
# Env: PROJECT (default: gcloud config), ZONE (europe-west1-b), IMAGE_FAMILY
# (bruh-sandbox), IMAGE_NAME (bruh-sandbox-<timestamp>), NETWORK, SUBNET,
# BUILDER_MACHINE_TYPE (e2-small), DISK_GB (10).
# --docker installs docker-ce (bruh joins the docker group); --binary skips the
# docker build and uses an already built trixie-compatible bruh-sandbox-guestd;
# --profile dev-tools (requires --docker) adds a development toolchain via setup-dev-tools.sh
# (go, node, bazel, bun, tilt, k3d, kubectl, helm); needs DISK_GB >= 30.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../.." && pwd)"
PROJECT="${PROJECT:-$(gcloud config get-value project 2>/dev/null)}"
ZONE="${ZONE:-europe-west1-b}"
IMAGE_FAMILY="${IMAGE_FAMILY:-bruh-sandbox}"
IMAGE_NAME="${IMAGE_NAME:-bruh-sandbox-$(date -u +%Y%m%d-%H%M%S)}"
MACHINE_TYPE="${BUILDER_MACHINE_TYPE:-e2-small}"
DISK_GB="${DISK_GB:-10}"
DOCKER=""
BINARY=""
PROFILE=""
DEV_TOOLS=""
while [ $# -gt 0 ]; do
    case "$1" in
        --docker) DOCKER="--docker" ;;
        --binary) BINARY="${2:?--binary PATH}"; shift ;;
        --profile)
            PROFILE="${2:?--profile dev-tools}"; shift
            [ "$PROFILE" = dev-tools ] || { echo "unknown profile: $PROFILE" >&2; exit 2; }
            DEV_TOOLS="--dev-tools" ;;
        -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done
[ -n "$PROJECT" ] || { echo "set PROJECT" >&2; exit 2; }
[ "$PROFILE" != dev-tools ] || [ -n "$DOCKER" ] || { echo "--profile dev-tools requires --docker" >&2; exit 2; }

WORK="$(mktemp -d)"
BUILDER="bruh-image-builder-$(date -u +%H%M%S)-$RANDOM"
cleanup() {
    gcloud compute instances delete "$BUILDER" --project "$PROJECT" --zone "$ZONE" --quiet >/dev/null 2>&1 || true
    rm -rf "$WORK"
}
trap cleanup EXIT

T0=$SECONDS
step() { echo "[$((SECONDS - T0))s] $*" >&2; }

if [ -z "$BINARY" ]; then
    step "building bruh-sandbox-guestd for trixie"
    docker build -f "$ROOT/crates/sandbox-guestd/Dockerfile" --target build -t bruh-sandbox-guestd-build "$ROOT"
    cid="$(docker create bruh-sandbox-guestd-build)"
    docker cp "$cid:/src/target/release/bruh-sandbox-guestd" "$WORK/bruh-sandbox-guestd"
    docker rm "$cid" >/dev/null
    BINARY="$WORK/bruh-sandbox-guestd"
fi

ssh-keygen -q -t ed25519 -N '' -C bruh -f "$WORK/key"
SSH=(ssh -i "$WORK/key" -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=no
     -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=5)

step "creating builder $BUILDER"
net=()
[ -n "${NETWORK:-}" ] && net+=(--network "$NETWORK")
[ -n "${SUBNET:-}" ] && net+=(--subnet "$SUBNET")
gcloud compute instances create "$BUILDER" --project "$PROJECT" --zone "$ZONE" \
    --machine-type "$MACHINE_TYPE" --image-family debian-13 --image-project debian-cloud \
    --boot-disk-size "${DISK_GB}GB" --boot-disk-type pd-balanced \
    --provisioning-model SPOT --instance-termination-action DELETE \
    --no-service-account --no-scopes "${net[@]}" \
    --metadata "block-project-ssh-keys=TRUE,enable-oslogin=FALSE,ssh-keys=bruh:$(cat "$WORK/key.pub")" >&2
IP="$(gcloud compute instances describe "$BUILDER" --project "$PROJECT" --zone "$ZONE" \
    --format 'value(networkInterfaces[0].accessConfigs[0].natIP)')"

step "waiting for ssh on $IP"
for _ in $(seq 120); do "${SSH[@]}" "bruh@$IP" true 2>/dev/null && break; sleep 3; done
"${SSH[@]}" "bruh@$IP" true

step "installing"
scp -q -i "$WORK/key" -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
    "$BINARY" "bruh@$IP:/tmp/bruh-sandbox-guestd"
scp -q -i "$WORK/key" -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
    "$HERE/setup-guest.sh" "$HERE/setup-dev-tools.sh" "bruh@$IP:/tmp/"
"${SSH[@]}" "bruh@$IP" "sudo bash /tmp/setup-guest.sh /tmp/bruh-sandbox-guestd $DOCKER $DEV_TOOLS"

step "stopping builder"
gcloud compute instances stop "$BUILDER" --project "$PROJECT" --zone "$ZONE" >&2

step "creating image $IMAGE_NAME"
gcloud compute images create "$IMAGE_NAME" --project "$PROJECT" --family "$IMAGE_FAMILY" \
    --source-disk "$BUILDER" --source-disk-zone "$ZONE" \
    --labels bruh-protocol=2 --description "bruh sandbox image: Debian 13, bruh-sandbox-guestd serve /run/bruh/guest.sock" >&2

step "done"
gcloud compute images describe "$IMAGE_NAME" --project "$PROJECT" --format 'value(selfLink)'

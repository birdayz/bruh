#!/usr/bin/env bash
# `just sandbox-install`: build and install the sandbox host on this machine.
#
#   /usr/local/libexec/bruh-sandbox-hostd    root, 0755   (release build)
#   /usr/local/libexec/bruh-sandbox-guestd   root, 0755   (static musl build)
#   /etc/systemd/system/bruh-sandbox-hostd.service
#   /etc/bruh/sandbox-hostd.json             root, 0600   only if absent
#   ~/bin/bruh                               includes `bruh sandbox`, also used over SSH
#   ~/bin/bruh-sandbox                       temporary launcher for frozen remote commands
#
# Run as the user who will use the host (it becomes allowed_uid); sudo is used
# for the root-owned parts. It does not start or restart the service.
set -euo pipefail

root=$(cd "$(dirname "$0")/../../.." && pwd)
cd "$root"
[[ $EUID != 0 ]] || { echo 'Run as your user, not root: sudo is used where needed.' >&2; exit 1; }
[[ $(uname -m) == x86_64 ]] || { echo 'Only x86_64 hosts are supported.' >&2; exit 1; }
command -v musl-gcc >/dev/null || { echo 'musl-gcc is needed for the static guest daemon (Arch: pacman -S musl).' >&2; exit 1; }

config=/etc/bruh/sandbox-hostd.json
data_dir=/var/lib/bruh-sandbox
# A new config puts data_dir on whatever filesystem will hold it: check that
# one (its nearest existing ancestor), before installing anything.
if ! sudo test -e "$config"; then
    probe=$data_dir
    while [[ ! -e $probe ]]; do probe=$(dirname "$probe"); done
    fstype=$(findmnt -n -o FSTYPE --target "$probe")
    if [[ $fstype != btrfs ]]; then
        echo "$data_dir would be on $fstype ($probe), not Btrfs. Mount a Btrfs filesystem there," >&2
        echo "or write $config yourself with a data_dir on Btrfs, and rerun." >&2
        exit 1
    fi
fi

echo '==> building bruh-sandbox-hostd and bruh (release)'
cargo build --locked --release -p bruh-sandbox-hostd -p bruh-cli

echo '==> building the static bruh-sandbox-guestd (musl)'
if command -v rustup >/dev/null; then
    rustup target list --installed | grep -qx x86_64-unknown-linux-musl ||
        rustup target add x86_64-unknown-linux-musl
elif [[ ! -d $(rustc --print target-libdir --target x86_64-unknown-linux-musl 2>/dev/null) ]]; then
    echo 'The x86_64-unknown-linux-musl Rust target is missing (Arch, distro Rust: pacman -S rust-musl).' >&2
    exit 1
fi
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc CC_x86_64_unknown_linux_musl=musl-gcc \
    cargo rustc --release -p bruh-sandbox-guestd --bin bruh-sandbox-guestd \
    --target x86_64-unknown-linux-musl \
    -- -C target-feature=+crt-static -C link-arg=-Wl,--no-dynamic-linker
guestd=target/x86_64-unknown-linux-musl/release/bruh-sandbox-guestd
if readelf -lW "$guestd" | grep -q INTERP || readelf -dW "$guestd" | grep -q NEEDED; then
    echo "$guestd is not static; hostd would refuse it." >&2
    exit 1
fi

echo '==> installing (sudo)'
sudo install -d -o root -g root -m 0755 /usr/local/libexec /etc/bruh
sudo install -o root -g root -m 0755 target/release/bruh-sandbox-hostd /usr/local/libexec/bruh-sandbox-hostd
sudo install -o root -g root -m 0755 "$guestd" /usr/local/libexec/bruh-sandbox-guestd
sudo install -o root -g root -m 0644 crates/sandbox-hostd/dist/bruh-sandbox-hostd.service \
    /etc/systemd/system/bruh-sandbox-hostd.service
sudo systemctl daemon-reload

if sudo test -e "$config"; then
    echo "==> keeping the existing $config"
else
    echo "==> writing $config (allowed_uid $(id -u); FULL networking, Docker and local images off)"
    # network.full: outbound IPv4 for sandboxes that ask for it (changes the
    # host firewall). docker.enabled: Docker engines inside sandboxes (needs
    # network.full). docker_daemon_images: docker-daemon: images from this
    # host's Docker engine (gives allowed_uid read access to all of its
    # images). All opt-in; see crates/sandbox-hostd/README.md.
    sudo install -o root -g root -m 0600 /dev/stdin "$config" <<EOF
{
  "data_dir": "$data_dir",
  "allowed_uid": $(id -u),
  "network": {"full": false},
  "docker": {"enabled": false},
  "docker_daemon_images": false
}
EOF
fi

echo '==> installing ~/bin/bruh (bruh sandbox) and the compatibility launcher'
install -d "$HOME/bin"
install -m 0755 target/release/bruh "$HOME/bin/bruh"
install -m 0755 crates/sandbox-cli/scripts/bruh-sandbox "$HOME/bin/bruh-sandbox"

if systemctl is-active --quiet bruh-sandbox-hostd; then
    echo 'bruh-sandbox-hostd is active; installation did not restart it or verify its running build.'
    echo 'Restarting disrupts ALL resident sandboxes on this host (KillMode=mixed).'
    echo 'Running targets are automatically replaced from retained current files; Paused RAM is lost'
    echo 'and those Paused targets become unsatisfied. Coordinate an outage with every owner first.'
    echo 'Only after that approval: sudo systemctl restart bruh-sandbox-hostd'
    echo 'Then match the installed artifact SHA-256 to /proc/<MainPID>/exe; see the README rollout procedure.'
else
    echo 'Start it with: sudo systemctl enable --now bruh-sandbox-hostd'
fi

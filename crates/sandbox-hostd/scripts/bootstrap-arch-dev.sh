#!/usr/bin/env bash
# Workstation development bootstrap, not a production installer.
# --dev-root-hours explicitly delegates FULL ROOT to the selected user through
# an expiring development runner. Do not use that flag on a shared/untrusted host.
set -euo pipefail
export PATH=/usr/bin:/bin
umask 022

user=${SUDO_USER:-}
hours=0
while (($#)); do
    case "$1" in
        --user) user=${2:?missing user}; shift 2 ;;
        --dev-root-hours) hours=${2:?missing hours}; shift 2 ;;
        *) printf 'Unknown argument: %s\n' "$1" >&2; exit 2 ;;
    esac
done
[[ $EUID == 0 ]] || { echo 'Run this script with sudo.' >&2; exit 1; }
[[ $user =~ ^[a-z_][a-z0-9_.-]*\$?$ ]] || { echo 'Supply --user USER.' >&2; exit 1; }
uid=$(id -u "$user")
[[ $uid != 0 ]] || { echo 'The development user must not be root.' >&2; exit 1; }
[[ $hours =~ ^([0-9]|1[0-9]|2[0-4])$ ]] || { echo 'Hours must be 0..24.' >&2; exit 1; }
[[ $(uname -m) == x86_64 ]] || { echo 'This bootstrap currently supports x86_64 only.' >&2; exit 1; }
command -v pacman >/dev/null || { echo 'This bootstrap is for Arch Linux.' >&2; exit 1; }

stage=$(mktemp -d /var/tmp/bruh-runsc-bootstrap.XXXXXX)
trap 'rm -rf -- "$stage"' EXIT

if ((hours > 0)); then
    runner=/usr/local/libexec/bruh-sandbox-dev-$uid
    rule=/etc/sudoers.d/bruh-sandbox-dev-$uid
    # Also the names RFC 0025's bootstrap used, so no second grant is added
    # beside an unexpired old one.
    for existing in "$runner" /usr/local/libexec/bruh-runsc-dev-"$uid"; do
        legacy_rule=/etc/sudoers.d/$(basename "$existing")
        [[ ! -e $existing && ! -e $legacy_rule ]] || {
            echo "Existing development grant found; revoke it before rerunning: sudo $existing --revoke" >&2
            exit 1
        }
    done
    expires=$(($(date +%s) + hours * 3600))
    install -d -m 0755 /usr/local/libexec /etc/sudoers.d
    cat > "$stage/runner" <<EOF
#!/usr/bin/bash
# Explicit temporary development-root delegation. This is NOT a sandbox.
set -euo pipefail
export PATH=/usr/bin:/bin
if [[ \$EUID != 0 || \${SUDO_UID:-} != $uid ]]; then
    echo 'Use sudo as the authorized development user.' >&2
    exit 1
fi
if (( \$(date +%s) >= $expires )); then
    rm -f -- '$rule' '$runner'
    echo 'Development root grant expired.' >&2
    exit 1
fi
if [[ \${1:-} == --revoke ]]; then
    rm -f -- '$rule' '$runner'
    echo 'Development root grant revoked.'
    exit 0
fi
((\$#)) || { echo 'Supply a command, or --revoke.' >&2; exit 2; }
exec /usr/bin/env -i PATH=/usr/local/bin:/usr/bin:/bin HOME=/root USER=root LOGNAME=root LANG=C.UTF-8 "\$@"
EOF
    bash -n "$stage/runner"
    printf '%s ALL=(root) NOPASSWD: %s\n' "$user" "$runner" > "$stage/sudoers"
    visudo -cf "$stage/sudoers"
    install -o root -g root -m 0755 "$stage/runner" "$runner"
    install -o root -g root -m 0440 "$stage/sudoers" "$rule"
    printf '\nFULL development root authority enabled for %s until %s.\n' "$user" "$(date -d "@$expires" --iso-8601=seconds)"
    printf 'Runner: sudo -n %s COMMAND [ARGS...]\n' "$runner"
    printf 'Revoke early: sudo -n %s --revoke\n\n' "$runner"
    # Even if the timer is unavailable or the machine reboots, the runner itself
    # checks the absolute expiry before executing ANY command.
    systemd-run --quiet --collect --unit="bruh-sandbox-dev-expire-$uid-$expires" \
        --on-active="${hours}h" /usr/bin/rm -f -- "$rule" "$runner" || \
        echo 'Expiry timer unavailable; the runner still enforces its absolute expiry.' >&2
fi

# No -Sy: do not perform an Arch partial-upgrade or an unsolicited full upgrade.
# If repository downloads fail, the explicitly authorized runner above remains
# usable to repair the setup while the operator is offline.
pacman -S --needed --noconfirm skopeo umoci attr btrfs-progs curl util-linux

release=20261026.0
target="/usr/local/lib/bruh-gvisor/release-$release-x86_64"
if [[ $(readlink /usr/local/bin/runsc || true) == "$target/runsc" &&
      $(readlink /usr/local/bin/gvisor-bin || true) == "$target/gvisor-bin" ]]; then
    echo "gVisor $release already installed."
else
url="https://storage.googleapis.com/gvisor/releases/release/$release/x86_64"
curl -fL --retry 2 --max-time 300 "$url/gvisor.tar.zstd" -o "$stage/gvisor.tar.zstd"
curl -fL --retry 2 --max-time 60 "$url/gvisor.tar.zstd.sha512" -o "$stage/gvisor.tar.zstd.sha512"
(cd "$stage" && sha512sum --check gvisor.tar.zstd.sha512)

for path in /usr/local/bin/runsc /usr/local/bin/gvisor-bin; do
    [[ ! -e $path && ! -L $path ]] || {
        echo "Refusing to overwrite existing runtime installation: $path" >&2
        exit 1
    }
done
install -d -m 0755 "$target" /usr/local/bin
tar --zstd --no-same-owner -xf "$stage/gvisor.tar.zstd" -C "$target"
chown -R root:root "$target"
chmod -R go-w "$target"
# Current gVisor releases require the sidecar directory beside runsc.
ln -s "$target/runsc" /usr/local/bin/runsc
ln -s "$target/gvisor-bin" /usr/local/bin/gvisor-bin
fi

printf '\n--- Installed prerequisites ---\n'
/usr/local/bin/runsc --version
skopeo --version
umoci --version
btrfs --version
printf '\nBootstrap complete. No sandbox service was installed or started.\n'
printf 'No disks were formatted and no persistent mounts were created.\n'

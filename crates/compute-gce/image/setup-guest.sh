#!/usr/bin/env bash
# Runs as root inside the temporary builder VM (Debian 13). See build-image.sh.
set -euo pipefail
trap 'echo "setup-guest.sh: line $LINENO failed: $BASH_COMMAND" >&2' ERR
export DEBIAN_FRONTEND=noninteractive

BINARY=${1:?usage: setup-guest.sh BINARY [--docker] [--dev-tools]}
DOCKER=0
DEV_TOOLS=0
for arg in "${@:2}"; do
    case "$arg" in
        --docker) DOCKER=1 ;;
        --dev-tools) DEV_TOOLS=1 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done
[ "$DEV_TOOLS" = 0 ] || [ "$DOCKER" = 1 ] || { echo "--dev-tools requires --docker" >&2; exit 2; }

apt-get update
apt-get install -y --no-install-recommends \
    bash git ca-certificates python3 python3-pip python3-venv build-essential pkg-config sudo \
    openssh-client openssh-server openssh-sftp-server \
    curl wget jq ripgrep fd-find less file rsync \
    zip unzip xz-utils bzip2 patch \
    procps psmisc lsof iproute2 iputils-ping dnsutils netcat-openbsd
ln -sf /usr/bin/fdfind /usr/local/bin/fd

if [ "$DOCKER" = 1 ]; then
    install -m 0755 -d /etc/apt/keyrings
    curl -fsSL https://download.docker.com/linux/debian/gpg -o /etc/apt/keyrings/docker.asc
    echo "deb [signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/debian $(. /etc/os-release && echo "$VERSION_CODENAME") stable" \
        > /etc/apt/sources.list.d/docker.list
    apt-get update
    apt-get install -y --no-install-recommends docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin
fi

# The builder logs in as bruh, so google-guest-agent creates it first with uid 1000.
id -u bruh >/dev/null 2>&1 || useradd --uid 1000 --create-home --shell /bin/bash bruh
[ "$(id -u bruh)" = 1000 ]
if [ "$(id -g bruh)" != 1000 ]; then
    # Debian's GCE image gives gid 1000 to google-sudoers; the guest agent only uses its name.
    [ "$(getent group google-sudoers | cut -d: -f3)" != 1000 ] || groupmod --gid 1500 google-sudoers
    groupmod --gid 1000 bruh
    chgrp -R 1000 /home/bruh
fi
[ "$DOCKER" = 1 ] && usermod -aG docker bruh
printf '%s\n' 'bruh ALL=(ALL:ALL) NOPASSWD: ALL' > /etc/sudoers.d/bruh
chmod 0440 /etc/sudoers.d/bruh
visudo -cf /etc/sudoers.d/bruh
install -d -o bruh -g bruh /workspace
install -d -m 1777 /var/tmp
printf '%s\n' 'TMPDIR=/var/tmp' >> /etc/environment

install -m 0755 "$BINARY" /usr/local/bin/bruh-sandbox-guestd

cat > /etc/systemd/system/bruh-sandbox-guestd.service <<'EOF'
[Unit]
Description=bruh sandbox guest service
After=local-fs.target

[Service]
User=bruh
Group=bruh
RuntimeDirectory=bruh
RuntimeDirectoryMode=0700
WorkingDirectory=/workspace
Environment=HOME=/home/bruh TMPDIR=/var/tmp
ExecStart=/usr/local/bin/bruh-sandbox-guestd serve /run/bruh/guest.sock
Restart=always
RestartSec=1

[Install]
WantedBy=multi-user.target
EOF
systemctl enable bruh-sandbox-guestd.service
[ "$DOCKER" = 1 ] && systemctl enable docker.service containerd.service

[ "$DEV_TOOLS" = 0 ] || bash "$(dirname "$0")/setup-dev-tools.sh"

systemctl disable --now apt-daily.timer apt-daily-upgrade.timer man-db.timer e2scrub_all.timer \
    apt-listchanges.timer dpkg-db-backup.timer exim4-base.timer google-oslogin-cache.timer 2>/dev/null || true
systemctl disable exim4.service nvmf-autoconnect.service grub-common.service google-oslogin-cache.service \
    google-osconfig-agent.service unattended-upgrades.service ModemManager.service 2>/dev/null || true
systemctl mask apt-daily.service apt-daily-upgrade.service 2>/dev/null || true

mkdir -p /var/lib/google
: > /var/lib/google/google_users
rm -f /home/bruh/.ssh/authorized_keys
apt-get clean
rm -rf /var/lib/apt/lists/* /var/log/journal/* /tmp/* /root/.cache
find /var/log -type f -exec truncate -s 0 {} +

# Every VM must generate its own host keys; google-guest-agent publishes them
# as guest attributes (hostkeys/) for the controller to pin.
rm -f /etc/ssh/ssh_host_*
: > /etc/machine-id
rm -f /var/lib/dbus/machine-id

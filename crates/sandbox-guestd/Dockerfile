# Build from repository root: docker build -f crates/sandbox-guestd/Dockerfile -t bruh-sandbox:dev .
FROM rust:1-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY third_party ./third_party
RUN cargo build --locked --release -p bruh-sandbox-guestd

# Development base: workloads use native /workspace I/O, not controller RPC/FUSE.
FROM rust:1-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7
RUN apt-get update && apt-get install -y --no-install-recommends \
    bash git ca-certificates python3 python3-pip python3-venv build-essential pkg-config sudo \
    openssh-client openssh-server openssh-sftp-server \
    curl wget jq ripgrep fd-find less file rsync \
    zip unzip xz-utils bzip2 patch \
    procps psmisc lsof iproute2 iputils-ping dnsutils netcat-openbsd \
    && rm -rf /var/lib/apt/lists/* \
    && ln -s /usr/bin/fdfind /usr/local/bin/fd \
    && rm -f /etc/ssh/ssh_host_* \
    && useradd --uid 1000 --create-home --shell /bin/bash sandbox \
    && printf '%s\n' 'sandbox ALL=(ALL:ALL) NOPASSWD: ALL' > /etc/sudoers.d/sandbox \
    && chmod 0440 /etc/sudoers.d/sandbox \
    && visudo -cf /etc/sudoers.d/sandbox \
    && mkdir -p /run/bruh /workspace /var/tmp \
    && chown sandbox:sandbox /run/bruh /workspace \
    && chmod 700 /run/bruh \
    && chmod 1777 /var/tmp \
    && test -x /usr/lib/openssh/sftp-server \
    && command -v git && command -v curl \
    && test -s /etc/ssl/certs/ca-certificates.crt \
    && getent passwd 1000
COPY --from=build /src/target/release/bruh-sandbox-guestd /usr/local/bin/bruh-sandbox-guestd
LABEL dev.bruh.compute.protocol="2"
USER 1000:1000
# Build/link temporary files belong on the persistent sandbox root filesystem.
ENV HOME=/home/sandbox \
    TMPDIR=/var/tmp
WORKDIR /workspace
# Provider adds --init for PID 1 reaping. No Docker socket or credentials inside.
# OpenSSH is installed, not started. Never bake a shared SSH host key into the image.
ENTRYPOINT ["/usr/local/bin/bruh-sandbox-guestd", "serve"]

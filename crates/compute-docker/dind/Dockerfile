# Build the ordinary image first, then: just sandbox-dind-image CONTEXT
ARG BASE_IMAGE=bruh-sandbox:dev
FROM ${BASE_IMAGE}
USER 0:0
# Moby's embedded DNS also calls iptables when dockerd --iptables=false.
# gVisor supports the legacy backend here, not nftables netlink.
RUN apt-get update && apt-get install -y --no-install-recommends \
    docker.io docker-cli iptables \
    && rm -rf /var/lib/apt/lists/* \
    && update-alternatives --set iptables /usr/sbin/iptables-legacy \
    && update-alternatives --set ip6tables /usr/sbin/ip6tables-legacy \
    && command -v dockerd && command -v docker && command -v iptables \
    && iptables --version && ip6tables --version
COPY crates/compute-docker/dind/bootstrap.py /usr/local/bin/bruh-dind
RUN chmod 755 /usr/local/bin/bruh-dind
LABEL dev.bruh.compute.dind="1"
# The provider, not an image VOLUME directive, owns/reclaims /var/lib/docker.
ENV DOCKER_HOST=unix:///var/run/docker.sock \
    TESTCONTAINERS_HOST_OVERRIDE=127.0.0.1
ENTRYPOINT ["/usr/local/bin/bruh-dind", "serve"]

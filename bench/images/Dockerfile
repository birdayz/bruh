# A Terminal-Bench task image plus what tbench's agents would otherwise
# install into it at the start of every trial, installed once. Built by
# `bench/tbench.py prepare` (and before every run), never by hand: the recipe
# hash it labels the image with is how a changed recipe gets rebuilt.
ARG BASE
FROM ${BASE}
ARG PACKAGES
ARG CLAUDE_VERSIONS
ARG BASE_USER=root
USER root
# Harbor's Claude Code install (curl bash nodejs npm procps) plus bruh's
# (ripgrep python3 coreutils), with recommends, exactly as at trial start. The
# package lists stay: after the runtime install they would be there too. An
# image without apt-get is left as it is, and the agents install at trial
# start there as they always did.
RUN if command -v apt-get >/dev/null 2>&1; then \
        apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y ${PACKAGES}; \
    else \
        echo "tbench: no apt-get here; agents will install at trial start" >&2; \
    fi
# Claude Code's releases, off PATH: bench/harbor/claude_code.py links one in
# for the Claude Code arms, and bruh's trials never see it.
RUN if command -v curl >/dev/null 2>&1 && command -v bash >/dev/null 2>&1; then \
        for v in ${CLAUDE_VERSIONS}; do \
            HOME=/tmp/claude-home bash -c "curl -fsSL https://downloads.claude.ai/claude-code-releases/bootstrap.sh | bash -s -- $v" \
            && mkdir -p /opt/tbench/claude/$v \
            && cp "$(readlink -f /tmp/claude-home/.local/bin/claude)" /opt/tbench/claude/$v/claude \
            && rm -rf /tmp/claude-home || exit 1; \
        done; \
    fi
USER ${BASE_USER}

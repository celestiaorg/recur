# What a Docker or Apple container sandbox runs (src/docker.rs, src/apple.rs): built on the machine
# it runs on, published nowhere. The egress gate beside each box is the same image.
FROM node:24.22.2-trixie-slim AS host
COPY host.tar.gz /
RUN mkdir /host && tar -xzf /host.tar.gz -C /host --strip-components=1 && chmod 755 /host/*

FROM node:24.22.2-trixie-slim
# The versions docs/remote.md was measured with. The CLIs do not update themselves in a box.
ARG CLAUDE_CODE=2.1.322
ARG CODEX=0.170.0
ARG OPENCODE=1.18.21
# Antigravity's Linux build, from the manifest its installer reads, checked as it checks it.
ARG AGY=1.5.25-4542227695927296
ARG AGY_ARM64_SHA512=dc0b974affde9623b159eec34d72fd48f0d220538a7fa60c68ff78615e65b732a3e02069f0c46c3c7d25493a19f9a6da6fe60dd71d35dc3eb1dc5718b747d446
ARG AGY_X64_SHA512=b14aeb6be86ba4111ed327e18c6b7b624bb17d34dbf9d72b9e3abb77af7caf1108a45fe6f480764f1e95adeb684bc4112642bc0ce4d5a7637a6eef74edf85e0a
# mise, which most projects' setup commands use to install their own tools.
ARG MISE=2026.12.7
ARG MISE_ARM64_SHA256=c62afb6a98df20fb9c874c69df6deea0e22390a47e3f5360c1a8977741307740
ARG MISE_X64_SHA256=76af7c63ab8c198f9a3e071839b6b3d1b68697d39e99b9af7d3b3c103abefc1d
# Nobody in a box is root, so what a toolchain needs to link is here already (rustup, node-gyp,
# cgo and Python wheels install to the home but call the system's cc).
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl gh git nftables openssh-client procps python3 ripgrep tzdata libjavascriptcoregtk-6.0-1 \
    build-essential pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
RUN npm install -g --no-fund --no-audit \
    @anthropic-ai/claude-code@$CLAUDE_CODE @openai/codex@$CODEX opencode-ai@$OPENCODE \
    && npm cache clean --force
RUN case "$(uname -m)" in x86_64|amd64) a=linux-x64/cli_linux_x64 s=$AGY_X64_SHA512;; *) a=linux-arm/cli_linux_arm64 s=$AGY_ARM64_SHA512;; esac \
    && curl -fsSL -o /tmp/agy.tgz "https://storage.googleapis.com/antigravity-public/antigravity-cli/$AGY/$a.tar.gz" \
    && echo "$s  /tmp/agy.tgz" | sha512sum -c - >/dev/null && tar -xzf /tmp/agy.tgz -C /tmp \
    && install -m 755 /tmp/antigravity /usr/local/bin/agy && rm -f /tmp/agy.tgz /tmp/antigravity
RUN case "$(uname -m)" in x86_64|amd64) a=x64 s=$MISE_X64_SHA256;; *) a=arm64 s=$MISE_ARM64_SHA256;; esac \
    && curl -fsSL -o /tmp/mise "https://github.com/jdx/mise/releases/download/v$MISE/mise-v$MISE-linux-$a" \
    && echo "$s  /tmp/mise" | sha256sum -c - >/dev/null && install -m 755 /tmp/mise /usr/local/bin/mise && rm -f /tmp/mise
RUN userdel -r node && useradd -m -u 1000 -s /bin/bash recur && mkdir -p /gate && chown recur /gate \
    && find / -xdev -type f -perm /6000 -exec chmod ug-s {} +
ENV DISABLE_AUTOUPDATER=1
WORKDIR /home/recur
COPY box.sh fence.sh gate.mjs /opt/recur/
COPY --from=host /host/ /opt/recur/

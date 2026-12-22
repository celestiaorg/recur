# What a Docker or Apple container sandbox runs (src/docker.rs, src/apple.rs): built on the machine
# it runs on, published nowhere. The egress gate beside each box is the same image.
FROM node:24.24.0-trixie-slim AS host
COPY host.tar.gz /
RUN mkdir /host && tar -xzf /host.tar.gz -C /host --strip-components=1 && chmod 755 /host/*

FROM node:24.24.0-trixie-slim
# The versions the 2026-12-17 run in docs/places.md checked. The CLIs do not update themselves in a box.
ARG CLAUDE_CODE=2.1.351
ARG CODEX=0.178.0
ARG OPENCODE=1.19.6
# Antigravity's Linux build, from the manifest its installer reads, checked as it checks it.
ARG AGY=1.6.0-6289397793030144
ARG AGY_ARM64_SHA512=ca6f71b519e4d00c010dc15895c49eddf51cd7701cd2a8c2629b2fa29d5e5f383600988d18f240531cf4318561315e2f133e51cb92d6e7b28043a152de8a4564
ARG AGY_X64_SHA512=213ec4765c6d34a570a65755ab67ffb3f64888be7481e2359873aaaa828a99bda23e8b982375a560d05026b52fa12a4750e791b129b78659a35a4fc0669ca843
# mise, which most projects' setup commands use to install their own tools.
ARG MISE=2026.12.10
ARG MISE_ARM64_SHA256=c24055395affb92b0382529f5761fe3bb825094b03a5aaca37b91f47d2ba2de5
ARG MISE_X64_SHA256=9de5b9bcd0b7e06762581ec0294a6b3bca49da30833a63256287a6ef87572470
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

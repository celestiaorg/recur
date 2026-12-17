# What an Incus sandbox runs (src/incus.rs): images:debian/13 with what the Dockerfile adds, built
# as root once on the server and published there. The gate beside each box is the same image.
# The versions the 2026-12-17 run in docs/places.md checked. The CLIs do not update themselves in a box.
CLAUDE_CODE=2.1.351
CODEX=0.178.0
OPENCODE=1.19.6
AGY=1.6.0-6289397793030144
AGY_ARM64_SHA512=ca6f71b519e4d00c010dc15895c49eddf51cd7701cd2a8c2629b2fa29d5e5f383600988d18f240531cf4318561315e2f133e51cb92d6e7b28043a152de8a4564
AGY_X64_SHA512=213ec4765c6d34a570a65755ab67ffb3f64888be7481e2359873aaaa828a99bda23e8b982375a560d05026b52fa12a4750e791b129b78659a35a4fc0669ca843
MISE=2026.12.10
MISE_ARM64_SHA256=c24055395affb92b0382529f5761fe3bb825094b03a5aaca37b91f47d2ba2de5
MISE_X64_SHA256=9de5b9bcd0b7e06762581ec0294a6b3bca49da30833a63256287a6ef87572470
set -e
i=0
until getent hosts deb.debian.org >/dev/null 2>&1; do
  i=$((i + 1)); [ $i -lt 60 ] || { echo "the build has no network"; exit 1; }; sleep 1
done
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends ca-certificates curl gh git openssh-client procps \
  python3 ripgrep tzdata libjavascriptcoregtk-6.0-1 nodejs npm build-essential pkg-config libssl-dev >/dev/null
npm install -g --no-fund --no-audit --loglevel=error \
  @anthropic-ai/claude-code@$CLAUDE_CODE @openai/codex@$CODEX opencode-ai@$OPENCODE
npm cache clean --force 2>/dev/null
case "$(uname -m)" in x86_64|amd64) a=linux-x64/cli_linux_x64 s=$AGY_X64_SHA512;; *) a=linux-arm/cli_linux_arm64 s=$AGY_ARM64_SHA512;; esac \
  && curl -fsSL -o /tmp/agy.tgz "https://storage.googleapis.com/antigravity-public/antigravity-cli/$AGY/$a.tar.gz" \
  && echo "$s  /tmp/agy.tgz" | sha512sum -c - >/dev/null && tar -xzf /tmp/agy.tgz -C /tmp \
  && install -m 755 /tmp/antigravity /usr/local/bin/agy && rm -f /tmp/agy.tgz /tmp/antigravity
case "$(uname -m)" in x86_64|amd64) a=x64 s=$MISE_X64_SHA256;; *) a=arm64 s=$MISE_ARM64_SHA256;; esac \
  && curl -fsSL -o /tmp/mise "https://github.com/jdx/mise/releases/download/v$MISE/mise-v$MISE-linux-$a" \
  && echo "$s  /tmp/mise" | sha256sum -c - >/dev/null && install -m 755 /tmp/mise /usr/local/bin/mise && rm -f /tmp/mise
apt-get clean && rm -rf /var/lib/apt/lists/*
id -u recur >/dev/null 2>&1 || useradd -m -u 1000 -s /bin/bash recur
mkdir -p /opt/recur
if [ -f /tmp/host.tar.gz ]; then
  tar -xzf /tmp/host.tar.gz -C /opt/recur --strip-components=1
  chmod 755 /opt/recur/*
  rm /tmp/host.tar.gz
fi

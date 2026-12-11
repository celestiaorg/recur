#!/bin/sh
# Runs a command from the repo root in the Linux build image (build/linux/Dockerfile),
# or directly when already on Linux. ARCH (amd64 / arm64, default the host's)
# picks the image platform; on a Mac anything but the host arch runs emulated.
# The cargo registry and target dir live in Docker volumes, so target on
# the Mac is never touched except for what the command copies there. The target
# volume is per distro: cargo does not rebuild when only the system libraries change.
set -eu

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
ARCH=$("$ROOT/build/linux/arch.sh")
export ARCH

if [ "$(uname -s)" = Linux ]; then
  cd "$ROOT" && exec "$@"
fi
docker info >/dev/null 2>&1 || { echo "Docker (or OrbStack) is required to build for Linux" >&2; exit 1; }
# One job per 4 GB of VM memory: test binaries link in parallel and each ld
# holds a few GB (Ubuntu 24.04's more than Debian 13's: 7 jobs on 16 GB ran out).
JOBS=$(( $(docker info --format '{{.MemTotal}}') / 4000000000 ))
IMAGE="recur-linux-build:$ARCH"
docker build -q --platform "linux/$ARCH" -t "$IMAGE" -f "$ROOT/build/linux/Dockerfile" "$ROOT/build/linux" >/dev/null
# WPE=1: the image plus WPE WebKit 2.54 (wpe.Dockerfile, the HTML preview spike).
if [ "${WPE:-}" = 1 ]; then
  docker build -q --platform "linux/$ARCH" --build-arg ARCH="$ARCH" -t "recur-linux-wpe:$ARCH" \
    -f "$ROOT/build/linux/wpe.Dockerfile" "$ROOT/build/linux" >/dev/null
  IMAGE="recur-linux-wpe:$ARCH"
fi
# mbx makes target a symlink into its cache: mount that at the same path so the link resolves.
REAL_TARGET=
# mbx gc can prune the cache dir and leave the link dangling, so recreate it.
if [ -L "$ROOT/target" ]; then
  mkdir -p "$(readlink "$ROOT/target")"
  REAL_TARGET=$(cd "$ROOT/target" && pwd -P)
fi
exec docker run --rm --init --platform "linux/$ARCH" \
  -v "$ROOT:/app" ${REAL_TARGET:+-v "$REAL_TARGET:$REAL_TARGET"} \
  -v "recur-linux-cargo-$ARCH:/usr/local/cargo/registry" \
  -v "recur-linux-target-ubuntu24.04-$ARCH:/target" \
  -e CARGO_TARGET_DIR=/target -e CARGO_BUILD_JOBS="$JOBS" -e ARCH -e VERSION -e RECUR_UPDATE_URL -e WPE_NETWORK \
  "$IMAGE" "$@"

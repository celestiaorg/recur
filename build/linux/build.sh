#!/bin/sh
# Release Linux build of the Rust port (run through in-docker.sh): writes
# target/package/recur-linux-<arch>/ with recur (the app), recur-cli
# and recur.png, the flat layout cliinstall and the desktop entry expect, and
# target/package/recur-host-linux-<arch>/ with recur-host and recur-cli.
set -eu

: "${ARCH:?ARCH is required}"
export CARGO_PROFILE_RELEASE_STRIP=symbols
export RECUR_VERSION="${VERSION:?VERSION is required}"
# Settings > Licenses (mise run generate:licenses).
export RECUR_LICENSES_MD="$PWD/target/licenses.md"
cargo build --release --locked -p recur-desktop -p recur-cli -p recur-host
OUT="target/package/recur-linux-$ARCH"
TARGET="${CARGO_TARGET_DIR:-target}/release"
rm -rf "$OUT" && mkdir -p "$OUT"
cp "$TARGET/recur" "$TARGET/recur-cli" "$OUT/"
cp build/appicon.png "$OUT/recur.png"
HOST="target/package/recur-host-linux-$ARCH"
rm -rf "$HOST" && mkdir -p "$HOST"
cp "$TARGET/recur-host" "$TARGET/recur-cli" "$HOST/"

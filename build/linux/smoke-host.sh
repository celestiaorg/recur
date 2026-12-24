#!/bin/sh
# Smoke test of the recur-host .deb in a clean Debian 13 container with no display
# (mise run linux:smoke): its dependencies bring in no GTK, WebKit, X11 or Wayland, it links
# nothing of theirs, and it starts as a user, pairs a device and stops cleanly.
set -eu

if [ "${1:-}" != inside ]; then
  ROOT=$(cd "$(dirname "$0")/../.." && pwd)
  : "${ARCH:?ARCH is required}"
  exec docker run --rm --init --platform "linux/$ARCH" -e ARCH \
    -v "$ROOT/target/package:/pkg:ro" -v "$ROOT/build/linux/smoke-host.sh:/smoke.sh:ro" \
    debian:trixie sh /smoke.sh inside
fi

fail() { echo "FAIL: $*"; cat /home/me/host.out /home/me/data/logs/*.log 2>/dev/null | tail -30; exit 1; }

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends "/pkg/recur-host-linux-$ARCH.deb" git curl procps >/dev/null
if dpkg -l | grep -E '^ii +(libgtk|libwebkitgtk|libwayland|libx11-6|libxcb1|libvulkan1|libgl1)'; then
  fail "display libraries came in with recur-host"
fi
[ "$(readlink -f /usr/bin/recur)" = /opt/recur/recur-cli ] || fail "/usr/bin/recur"
ldd /opt/recur/recur-host
if ldd /opt/recur/recur-host /opt/recur/recur-cli | grep -E 'not found|libgtk|libwebkitgtk|libX|libwayland|libxcb'; then
  fail "links"
fi
echo "ok: recur-host links no display library"

useradd -m me
cat > /home/me/session.sh <<'EOF'
set -eu
export HOME=/home/me RECUR_DATA_DIR=/home/me/data RECUR_WORKTREES_DIR=/home/me/worktrees
recur host > "$HOME/host.out" 2>&1 &
PID=$!
i=0
until recur host status > "$HOME/status.out" 2>&1 && grep -q '127.0.0.1:7391' "$HOME/status.out"; do
  i=$((i + 1)); [ $i -gt 120 ] && { cat "$HOME/status.out"; echo "never listened"; exit 1; }
  kill -0 $PID 2>/dev/null || { echo "host exited"; exit 1; }
  sleep 0.5
done
cat "$HOME/status.out"
curl -fsS http://127.0.0.1:7391/health | grep -q '"product":"recur"'
CODE=$(recur host pair | sed -n 's/^Pairing code for .*: //p')
curl -fsS -d "{\"code\":\"$CODE\",\"name\":\"Smoke\",\"kind\":\"desktop\"}" http://127.0.0.1:7391/pair | grep -q '"token"'
recur host devices | grep -q Smoke
[ "$(stat -c %a "$RECUR_DATA_DIR/remote.json")" = 600 ]
recur config set simplify false
recur host install --print | grep -q 'ExecStart="/opt/recur/recur-host"'
kill -TERM $PID
wait $PID
[ ! -S "$RECUR_DATA_DIR/open.sock" ]
EOF
su me -s /bin/sh -c 'env -u DISPLAY -u WAYLAND_DISPLAY sh /home/me/session.sh' || fail "session"
echo "ok: recur-host started with no display, paired a device and stopped cleanly"

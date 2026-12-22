#!/bin/sh
# Keeps a box up for $1 seconds, or until /run/recur/until says so, which `extend` moves, or until
# its host has ended and did not come back: a host that is done ends. It runs as root with no
# capability but KILL, so nothing the agents run can move the time or end it later.
umask 022
mkdir -p /run/recur
echo $(($(date +%s) + $1)) > /run/recur/until
end() {
  pkill -TERM -x recur-host
  i=0
  while pgrep -x recur-host >/dev/null && [ $i -lt 300 ]; do
    i=$((i + 1)); sleep 0.1
  done
  exit 0
}
trap end TERM INT
seen=
gone=0
while [ "$(date +%s)" -lt "$(cat /run/recur/until)" ]; do
  if pgrep -x recur-host >/dev/null; then
    seen=1 gone=0
  elif [ -n "$seen" ]; then
    gone=$((gone + 1))
    # Longer than replacing the host takes.
    [ $gone -ge 30 ] && break
  fi
  sleep 2 &
  wait $!
done
end

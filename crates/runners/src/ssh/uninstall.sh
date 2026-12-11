# Set before this: erase force.
umask 077
PATH="$PATH:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"; export PATH
trap '' PIPE
say() { printf 'RECUR:%s=%s\n' "$1" "$2" 2>/dev/null; }
root="$HOME/.local/share/recur-host"
cli="$root/current/recur-cli"
if [ "$(uname -s)" = Darwin ]; then data=${RECUR_DATA_DIR:-$HOME/Library/Application Support/Recur}
else
  data=${RECUR_DATA_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/Recur}
  if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then
    XDG_RUNTIME_DIR="/run/user/$(id -u)"; export XDG_RUNTIME_DIR
  fi
fi
if [ -x "$cli" ] && [ -d "$data" ]; then
  if "$cli" host status --json >/dev/null 2>&1; then
    if [ "$force" = yes ]; then out=$("$cli" host stop 2>&1); else out=$("$cli" host stop --if-idle 2>&1); fi \
      || { say failed busy; say why "$out"; exit 1; }
  fi
  "$cli" host uninstall >/dev/null 2>&1
fi
# Also an app's, or a host's that was installed another way.
runs() { { cat /proc/net/unix 2>/dev/null || netstat -an -f unix 2>/dev/null; } | grep -qF "$data/open.sock"; }
i=0
while [ "$erase" = yes ] && runs; do
  i=$((i+1))
  [ $i -lt 100 ] || { say failed busy; say why "a Recur runs there on $data"; exit 1; }
  sleep 0.1
done
rm -rf "$root"
if [ "$erase" = yes ]; then
  rm -rf "$data" "${RECUR_WORKTREES_DIR:-$HOME/.recur/worktrees}"
fi
[ -e "$root" ] && say failed disk
say end yes

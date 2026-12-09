# Set before this: version sha512 url port service force packages. The archive is standard input
# unless it is fetched from $url or is here already. Every step can run again; until `switch` the
# old version is untouched.
mask=$(umask)
umask 077
LC_ALL=C; export LC_ALL
PATH="$PATH:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"; export PATH
# The connection may end at any time (without a tty nothing is hung up): what began to change is
# finished all the same.
trap '' PIPE
say() { printf 'RECUR:%s=%s\n' "$1" "$2" 2>/dev/null; }
fail() { say failed "$1"; say why "$(printf %s "$2" | tr '\n' ' ')"; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }
os=$(uname -s)
root="$HOME/.local/share/recur-host"
if [ "$os" = Darwin ]; then
  data=${RECUR_DATA_DIR:-$HOME/Library/Application Support/Recur}
else
  data=${RECUR_DATA_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/Recur}
  if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then
    XDG_RUNTIME_DIR="/run/user/$(id -u)"; export XDG_RUNTIME_DIR
  fi
fi
cli="$root/current/recur-cli"
mkdir -p "$root" && chmod 700 "$root" || fail disk "cannot write $root"

# One at a time. A lock of a process that is gone is nobody's.
lock="$root/.lock"
if ! mkdir "$lock" 2>/dev/null; then
  pid=$(cat "$lock/pid" 2>/dev/null)
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then fail locked ""; fi
  # Between its mkdir and its pid, another may be starting.
  [ -n "$pid" ] || sleep 2
  [ "$(cat "$lock/pid" 2>/dev/null)" = "$pid" ] || fail locked ""
  rm -rf "$lock"; mkdir "$lock" 2>/dev/null || fail locked ""
fi
echo $$ > "$lock/pid"
trap 'rm -rf "$lock" "$root"/.part.* "$root"/.stage.* "$root"/.link.*' EXIT

digest() { if has sha512sum; then sha512sum < "$1"; else shasum -a 512 < "$1"; fi | cut -d ' ' -f 1; }
link() {
  rm -f "$root/.link.$$" && ln -s "$1" "$root/.link.$$" || return 1
  if [ "$os" = Darwin ]; then mv -fh "$root/.link.$$" "$root/current"
  else mv -fT "$root/.link.$$" "$root/current"; fi
}
status() { [ -x "$cli" ] && [ -d "$data" ] && "$cli" host status --json 2>/dev/null; }

if [ -n "$packages" ]; then
  out=$(sh -c "$packages" </dev/null 2>&1) || fail packages "$(printf '%s' "$out" | tail -n 3)"
fi

put() {
  dir="$root/$version"
  if [ -x "$dir/recur-host" ] && [ "$(cat "$dir/.sha512" 2>/dev/null)" = "$sha512" ]; then
    say put already; return
  fi
  part="$root/.part.$$"
  if [ -n "$url" ]; then
    if ! { has curl && curl -fsSL --proto '=https' --proto-redir '=https' --connect-timeout 15 \
      --max-time 900 -o "$part" "$url" </dev/null 2>/dev/null; } || [ "$(digest "$part")" != "$sha512" ]; then
      fail fetch ""
    fi
    say put fetched
  else
    cat > "$part" || fail disk "$(df -Pk "$root" | tail -n 1)"
    [ -s "$part" ] || fail copy ""
    [ "$(digest "$part")" = "$sha512" ] || fail copy "the copy is not whole"
    say put copied
  fi
  stage="$root/.stage.$$"
  out=$(mkdir "$stage" && tar -xzf "$part" -C "$stage" --strip-components=1 2>&1) || fail disk "$out"
  chmod 700 "$stage/recur-host" "$stage/recur-cli" || fail disk "no recur-host in the archive"
  out=$("$stage/recur-host" --version 2>&1 </dev/null) || fail run "$out"
  [ "$out" = "$version" ] || fail run "it says it is version $out"
  echo "$sha512" > "$stage/.sha512" || fail disk "cannot write $stage"
  sync 2>/dev/null
  if [ -e "$dir" ]; then rm -rf "$dir.old" && mv "$dir" "$dir.old"; fi
  mv "$stage" "$dir" || fail disk "cannot write $dir"
  rm -rf "$dir.old" "$part"
}

end_host() {
  status >/dev/null || return 0
  if [ "$force" = yes ]; then out=$("$cli" host stop 2>&1); else out=$("$cli" host stop --if-idle 2>&1); fi
}

detached() {
  mkdir -p "$data/logs" || return 1
  (
    cd "$HOME" || exit 1
    umask "$mask"
    # Again after a crash; not after a clean end, which is how `recur host stop` leaves it.
    loop='n=0; while [ $n -lt 20 ]; do "$0" "$@" && exit; n=$((n+1)); sleep 5; done'
    if has setsid; then setsid=setsid; else setsid=; fi
    $setsid sh -c "$loop" "$root/current/recur-host" --listen "127.0.0.1:$port" \
      </dev/null >>"$data/logs/host.out.log" 2>&1 &
  )
}

start() {
  used=$service
  if [ "$service" = systemd ] && [ ! -e "/var/lib/systemd/linger/$(id -un)" ]; then
    # Without it the user's services end with this login.
    loginctl enable-linger </dev/null >/dev/null 2>&1
    if [ ! -e "/var/lib/systemd/linger/$(id -un)" ]; then used=detached; say linger no; fi
  fi
  if [ "$used" = detached ]; then
    "$cli" host uninstall >/dev/null 2>&1
    detached
  else
    out=$(RECUR_HOST_BIN="$root/current/recur-host" "$cli" host install --listen "127.0.0.1:$port" 2>&1 </dev/null)
  fi
  say service "$used"
}

answers() {
  i=0
  while [ $i -lt 120 ]; do
    case $(status) in *"\"app\":\"$1\""*) case $(status) in *'"listen":"'*) return 0;; esac;; esac
    i=$((i+1)); sleep 0.5
  done
  return 1
}

before=$(readlink "$root/current" 2>/dev/null)
put
if [ "$before" = "$version" ] && answers_now=$(status); then
  case $answers_now in *"\"app\":\"$version\""*) say status "$answers_now"; exit 0;; esac
fi
end_host || fail busy "$out"
# A copy from a try that ended here is of the same state: the host has not run since.
keep="$root/.before"
if [ -n "$before" ] && [ "$before" != "$version" ] && [ -f "$data/recur.db" ]; then
  rm -rf "$keep" && mkdir "$keep" && cp -p "$data"/recur.db* "$keep"/ || fail disk "no room to copy recur.db"
fi
link "$version" || fail disk "cannot switch $root/current"
start
if answers "$version"; then
  status > "$root/.status" && say status "$(cat "$root/.status")"; rm -rf "$root/.status" "$keep"
  for d in "$root"/*; do
    case ${d##*/} in current|"$version"|"$before") ;; *) rm -rf "$d";; esac
  done
  exit 0
fi
log=$(tail -n 5 "$data/logs/host.out.log" 2>/dev/null)
"$cli" host stop >/dev/null 2>&1
if [ "$used" = detached ]; then
  for p in $(ps -A -o pid= -o args= 2>/dev/null | grep -F "$root/current/recur-host" | grep -v grep | awk '{print $1}'); do
    kill "$p" 2>/dev/null
  done
else "$cli" host uninstall >/dev/null 2>&1; fi
if [ -z "$before" ] || [ "$before" = "$version" ]; then fail start "$out $log"; fi
sleep 1
if [ -d "$keep" ]; then
  # A log of the newer database must not be read into the older one.
  rm -f "$data"/recur.db-wal "$data"/recur.db-shm
  cp -p "$keep"/recur.db* "$data"/
fi
link "$before"; start
answers "$("$root/$before/recur-host" --version)" && fail rolledback "$out $log"
fail start "$out $log; $before does not start either"

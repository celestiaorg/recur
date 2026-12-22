# Reads; changes nothing.
umask 077
LC_ALL=C; export LC_ALL
PATH="$PATH:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"; export PATH
say() { printf 'RECUR:%s=%s\n' "$1" "$2"; }
has() { command -v "$1" >/dev/null 2>&1; }
os=$(uname -s)
say os "$os"
say arch "$(uname -m)"
say home "$HOME"
say uid "$(id -u)"
say user "$(id -un 2>/dev/null)"
say libc "$(getconf GNU_LIBC_VERSION 2>/dev/null)"
[ -r /etc/os-release ] && say distro "$(. /etc/os-release; echo "${ID:-} ${ID_LIKE:-}")"
[ -r /etc/os-release ] && say name "$(. /etc/os-release; echo "${PRETTY_NAME:-}")"
[ "$os" = Darwin ] && say name "macOS $(sw_vers -productVersion 2>/dev/null)"
say df "$(df -Pk "$HOME" 2>/dev/null | tail -n 1)"
[ -w "$HOME" ] && say writable yes

if [ "$os" = Darwin ]; then
  launchctl print "gui/$(id -u)" >/dev/null 2>&1 && say launchd yes
  data=${RECUR_DATA_DIR:-$HOME/Library/Application Support/Recur}
  xcode-select -p >/dev/null 2>&1 || say no-git yes
  say ports "$(netstat -an -p tcp 2>/dev/null | grep LISTEN | tr '\n' ';')"
else
  if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then
    XDG_RUNTIME_DIR="/run/user/$(id -u)"; export XDG_RUNTIME_DIR
  fi
  [ -d /run/systemd/system ] && say systemd yes
  has systemctl && systemctl --user show-environment >/dev/null 2>&1 && say user-systemd yes
  [ -e "/var/lib/systemd/linger/$(id -un)" ] && say linger yes
  data=${RECUR_DATA_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/Recur}
  has git || say no-git yes
  has ps || say no-ps yes
  ca=
  for f in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt /etc/ssl/cert.pem \
    /etc/ssl/ca-bundle.pem /etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem; do
    [ -e "$f" ] && ca=yes
  done
  [ -n "$ca" ] || say no-ca yes
  jsc=
  for f in /usr/lib/*/libjavascriptcoregtk-6.0.so.1 /usr/lib64/libjavascriptcoregtk-6.0.so.1 \
    /usr/lib/libjavascriptcoregtk-6.0.so.1; do
    [ -e "$f" ] && jsc=yes
  done
  [ -n "$jsc" ] || { ldconfig -p 2>/dev/null | grep -q 'libjavascriptcoregtk-6\.0\.so\.1'; } || say no-jsc yes
  say ports "$(cat /proc/net/tcp /proc/net/tcp6 2>/dev/null | grep ' 0A ' | tr '\n' ';')"
fi
has tar || say no-tar yes
has gzip || say no-gzip yes
has sha512sum || has shasum || say no-sha yes
has curl && say curl yes
say data "$data"

root="$HOME/.local/share/recur-host"
if [ -x "$root/current/recur-host" ]; then
  say installed "$(readlink "$root/current")"
  say version "$("$root/current/recur-host" --version 2>/dev/null)"
fi
for cli in "$root/current/recur-cli" "$(command -v recur 2>/dev/null)" /opt/recur/recur-cli \
  /Applications/Recur.app/Contents/MacOS/recur-cli "$HOME/Applications/Recur.app/Contents/MacOS/recur-cli"; do
  if [ -n "$cli" ] && [ -x "$cli" ]; then
    say cli "$cli"
    [ -d "$data" ] && say status "$("$cli" host status --json 2>/dev/null)"
    break
  fi
done
[ -S "$data/open.sock" ] && say socket yes
say end yes

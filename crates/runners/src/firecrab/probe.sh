# Reads; changes nothing.
LC_ALL=C; export LC_ALL
PATH="$PATH:$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"; export PATH
say() { printf 'RECUR:%s=%s\n' "$1" "$2"; }
say user "$(id -un)"
say uid "$(id -u)"
say os "$(uname -s)"
say arch "$(uname -m)"
if [ "$(uname -s)" = Darwin ]; then
  say name "macOS $(sw_vers -productVersion 2>/dev/null)"
  say chip "$(sysctl -n machdep.cpu.brand_string 2>/dev/null)"
elif [ -r /etc/os-release ]; then
  . /etc/os-release
  say name "${PRETTY_NAME:-}"
fi
[ -e /dev/kvm ] && say kvm yes
[ -d /run/systemd/system ] && say systemd yes
command -v firecrab >/dev/null 2>&1 && say cli "$(firecrab --version 2>/dev/null | head -n 1)"
a=$(curl -fsS -m 3 http://127.0.0.1:5523/api/info 2>/dev/null) &&
  say api "$(printf %s "$a" | sed -n 's/.*"version" *: *"\([^"]*\)".*/\1/p')"
command -v systemctl >/dev/null 2>&1 && [ "$(systemctl is-active dnsmasq 2>/dev/null)" = active ] && say dnsmasq yes
[ -e /etc/udev/rules.d/90-recur-firecrab-bridges.rules ] && say bridges yes
sudo -n true >/dev/null 2>&1 && say sudo yes
say end yes

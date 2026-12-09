# Reads; changes nothing.
LC_ALL=C; export LC_ALL
PATH="$PATH:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"; export PATH
say() { printf 'RECUR:%s=%s\n' "$1" "$2"; }
say user "$(id -un)"
say uid "$(id -u)"
if [ -r /etc/os-release ]; then
  . /etc/os-release
  say id "${ID:-}"
  say like "${ID_LIKE:-}"
  say version "${VERSION_ID:-}"
  say name "${PRETTY_NAME:-}"
fi
command -v incus >/dev/null 2>&1 && say incus "$(incus --version 2>/dev/null)"
id -nG | tr ' ' '\n' | grep -qx incus-admin && say admin yes
getent group incus-admin | cut -d: -f4 | tr ',' '\n' | grep -qx "$(id -un)" && say listed yes
incus profile device get default root pool >/dev/null 2>&1 && say initialized yes
[ -e /dev/kvm ] && say kvm yes
command -v qemu-system-x86_64 >/dev/null 2>&1 || command -v qemu-system-aarch64 >/dev/null 2>&1 && say qemu yes
command -v dockerd >/dev/null 2>&1 && say docker yes
[ -e /etc/systemd/system/docker.service.d/recur-incus.conf ] && say forward yes
sudo -n true >/dev/null 2>&1 && say sudo yes
say end yes

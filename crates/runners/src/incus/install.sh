# What Recur may run as root on a server to set Incus up, by section. Settings > Sandboxes shows
# the lines a server needs, exactly as they are here with the user's name for USER, and runs those
# only, after a click. Every line may run again.
## apt
apt-get update
DEBIAN_FRONTEND=noninteractive apt-get install -y incus
## dnf
dnf install -y incus
grep -q '^root:' /etc/subuid || echo 'root:1000000:1000000000' >> /etc/subuid
grep -q '^root:' /etc/subgid || echo 'root:1000000:1000000000' >> /etc/subgid
systemctl enable --now incus.socket
## group
usermod -aG incus-admin USER
## init
incus profile device get default root pool >/dev/null 2>&1 || incus admin init --minimal
## docker
printf '#!/bin/sh\nfor r in "-i rb-+" "-o rb-+" "-i ro-+" "-o ro-+"; do iptables -C FORWARD $r -j ACCEPT 2>/dev/null || iptables -I FORWARD $r -j ACCEPT; done\n' > /usr/local/sbin/recur-incus-forward
chmod 755 /usr/local/sbin/recur-incus-forward
mkdir -p /etc/systemd/system/docker.service.d
printf '[Service]\nExecStartPost=/usr/local/sbin/recur-incus-forward\n' > /etc/systemd/system/docker.service.d/recur-incus.conf
systemctl daemon-reload
/usr/local/sbin/recur-incus-forward

# In a box that runs, as root, with box.sh on standard input: Recur's user, and box.sh, which ends
# the VM at its time (a reboot ends a Firecracker VM). Any image with sh, setpriv and sshd will do.
umask 022
id -u recur >/dev/null 2>&1 || useradd -m -u 1000 -s /bin/sh recur || exit 1
[ "$(id -u recur)" = 1000 ] || { echo "The user recur in this image is not uid 1000."; exit 1; }
# Firecrab imports an image with every file owned by root.
mkdir -p /home/recur && { [ "$(stat -c %u /home/recur)" = 1000 ] || chown -R recur:recur /home/recur; } || exit 1
command -v setpriv >/dev/null 2>&1 || { echo "This image has no setpriv (util-linux), which a sandbox in Firecrab needs."; exit 1; }
mkdir -p /opt/recur && cat > /opt/recur/box.sh.new && mv /opt/recur/box.sh.new /opt/recur/box.sh || exit 1
pgrep -f '^sh /opt/recur/box.sh' >/dev/null && exit 0
setsid sh -c 'sh /opt/recur/box.sh 300; sync; /etc/firecrab/busybox reboot -f || reboot -f' </dev/null >/dev/null 2>&1 &

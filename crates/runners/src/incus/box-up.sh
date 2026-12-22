# In a box that runs, as root, with box.sh on standard input: Recur's user, and the service that
# stops the box at its time. Any image with systemd and sh will do.
umask 022
command -v systemctl >/dev/null 2>&1 || { echo "This image has no systemd, which a sandbox in Incus needs."; exit 1; }
id -u recur >/dev/null 2>&1 || useradd -m -u 1000 -s /bin/bash recur || exit 1
[ "$(id -u recur)" = 1000 ] || { echo "The user recur in this image is not uid 1000."; exit 1; }
mkdir -p /opt/recur && cat > /opt/recur/box.sh.new && mv /opt/recur/box.sh.new /opt/recur/box.sh || exit 1
cat > /etc/systemd/system/recur-box.service <<'END'
[Unit]
Description=Recur: stops this sandbox at its time
SuccessAction=poweroff
FailureAction=poweroff
[Service]
ExecStart=/bin/sh /opt/recur/box.sh 300
TimeoutStopSec=40
[Install]
WantedBy=multi-user.target
END
systemctl daemon-reload && systemctl enable -q recur-box && systemctl start recur-box

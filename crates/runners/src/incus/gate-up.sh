# In a gate that runs, as root, with the box's address in $box: the gate's service, and an address
# on its second network, which has no route.
umask 022
[ -x /usr/bin/node ] && [ -f /opt/recur/gate.mjs ] || { echo "The gate's image is not Recur's own."; exit 1; }
mkdir -p /etc/recur /gate && chown recur /gate || exit 1
printf 'RECUR_BOX=%s\n' "$box" > /etc/recur/gate
cat > /etc/systemd/network/10-recur.network <<'END'
[Match]
Name=eth*
[Network]
DHCP=ipv4
END
cat > /etc/systemd/system/recur-gate.service <<'END'
[Unit]
Description=Recur: the one way in and out of a sandbox
[Service]
User=recur
EnvironmentFile=/etc/recur/gate
ExecStart=/usr/bin/node /opt/recur/gate.mjs
Restart=always
[Install]
WantedBy=multi-user.target
END
networkctl reload && systemctl daemon-reload && systemctl enable -q recur-gate && systemctl restart recur-gate

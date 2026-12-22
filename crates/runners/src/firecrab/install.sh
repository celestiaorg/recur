# What Recur may run to set Firecrab up, by section, as the user who signs in: its installers ask
# sudo for what needs root. Settings > Sandboxes shows the lines a machine needs, exactly as they
# are here, and runs those only, after a click. Every line may run again. Each installer is the
# one of the release Recur was made with, checked against that release's SHA256SUMS.
## linux
curl -fsSLo /tmp/firecrab-install.sh https://github.com/SteelCrab/firecrab/releases/download/v0.4.4/install.sh
echo '7e060590a5f4e2a8b5292679efc6cbcca521e1f0de6d8d6d31bca83fd1426d3b  /tmp/firecrab-install.sh' | sha256sum -c -
bash /tmp/firecrab-install.sh --version v0.4.4
## dnsmasq
sudo systemctl disable --now dnsmasq
sudo systemctl restart firecrab-helper
## bridges
echo 'ACTION=="add", SUBSYSTEM=="net", KERNEL=="mnb*", RUN+="/usr/sbin/bridge fdb replace $attr{address} dev %k self local"' | sudo tee /etc/udev/rules.d/90-recur-firecrab-bridges.rules >/dev/null
sudo udevadm control --reload
## macos
curl -fsSLo /tmp/firecrab-install-cli.sh https://github.com/SteelCrab/firecrab/releases/download/v0.4.4/install-cli.sh
echo 'e016e1359ae7ebe89d424fcf787d9fed56cf6026322786757f536814ed3bdce3  /tmp/firecrab-install-cli.sh' | shasum -a 256 -c -
sh /tmp/firecrab-install-cli.sh --version v0.4.4
"$HOME/.local/bin/firecrab" service install --yes

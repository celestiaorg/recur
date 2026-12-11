#!/bin/sh
# What an Apple container box runs first (src/apple.rs), as root with KILL and NET_ADMIN only. Its
# network has the Mac on it, so its own kernel lets nothing in or out but the gate, whose address
# the driver adds to the two empty chains once it is known. Programs that would make the box's user
# root lose that bit first: `container` has no no-new-privileges. If any of it fails the box ends.
set -e
find / -xdev -type f -perm /6000 -exec chmod ug-s {} + 2>/dev/null || true
nft -f - <<'EOF'
table inet recur {
  chain gate_out {
  }
  chain gate_in {
  }
  chain out {
    type filter hook output priority 0; policy drop;
    oifname "lo" accept
    jump gate_out
  }
  chain in {
    type filter hook input priority 0; policy drop;
    iifname "lo" accept
    jump gate_in
  }
}
EOF
mkdir -p /run/recur
touch /run/recur/closed
exec sh /opt/recur/box.sh "$@"

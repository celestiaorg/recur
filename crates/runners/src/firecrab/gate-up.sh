# In a gate that runs, as root, with the box's address in $box and a public name server in $dns,
# since its network's own resolver answers nothing outside: the gate, as Recur's user.
umask 022
[ -x /usr/bin/node ] && [ -f /opt/recur/gate.mjs ] || { echo "The gate's image is not Recur's own."; exit 1; }
printf 'nameserver %s\n' "$dns" > /etc/resolv.conf || exit 1
mkdir -p /gate && chown recur /gate || exit 1
[ -f /gate/rule ] || echo '[]' > /gate/rule
pgrep -f '^node /opt/recur/gate.mjs' >/dev/null && exit 0
RECUR_BOX=$box setsid setpriv --reuid=1000 --regid=1000 --init-groups env HOME=/home/recur \
  sh -c 'while :; do node /opt/recur/gate.mjs; sleep 1; done' </dev/null >/dev/null 2>&1 &

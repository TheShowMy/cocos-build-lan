#!/bin/sh
# Run on the Ubuntu storage host. Standard input must be the builder's public key.
set -eu
umask 077
[ "$(id -u)" = 0 ]
read -r type key comment
[ "$type" = ssh-ed25519 ]
printf '%s %s\n' "$type" "$key" | ssh-keygen -lf -
home=/var/lib/cblstore
if ! id cblstore >/dev/null 2>&1; then
  useradd --system --create-home --home-dir "$home" --shell /usr/sbin/nologin cblstore
fi
[ "$(getent passwd cblstore | cut -d: -f6-7)" = "$home:/usr/sbin/nologin" ]
install -d -m 0700 -o cblstore -g cblstore "$home/.ssh"
auth="$home/.ssh/authorized_keys"
entry="from=\"192.168.2.27\",restrict,port-forwarding,permitopen=\"127.0.0.1:8333\",command=\"/bin/false\" $type $key cbl-store"
if [ -f "$auth" ]; then
  [ "$(cat "$auth")" = "$entry" ] || { echo "现有公钥不匹配，未覆盖" >&2; exit 1; }
else
  printf '%s\n' "$entry" > "$auth"
  chown cblstore:cblstore "$auth"
fi
config=/etc/ssh/sshd_config.d/01-cbl-store.conf
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
# Introducing the first AllowUsers would deny every existing login.
if /usr/sbin/sshd -T | grep -q '^allowusers '; then
  printf '%s\n' 'AllowUsers cblstore@192.168.2.27' > "$tmp"
fi
cat >> "$tmp" <<'CONF'
Match User cblstore
    AuthenticationMethods publickey
    PasswordAuthentication no
    KbdInteractiveAuthentication no
    AllowTcpForwarding local
    AllowStreamLocalForwarding no
    PermitOpen 127.0.0.1:8333
    PermitListen none
    AllowAgentForwarding no
    X11Forwarding no
    PermitTTY no
    PermitTunnel no
    MaxSessions 0
Match all
CONF
if [ -e "$config" ]; then
  cmp "$config" "$tmp"
else
  install -m 0600 "$tmp" "$config"
  if ! /usr/sbin/sshd -t; then rm -f "$config"; exit 1; fi
fi
/usr/sbin/sshd -t
systemctl reload ssh

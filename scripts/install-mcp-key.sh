#!/bin/bash
# Run as the build user. Read a dedicated Ed25519 PUBLIC key on stdin.
set -euo pipefail
umask 077
[[ $(uname -sm) = 'Darwin arm64' && $(id -u) != 0 ]] || exit 1
source_ip=${1:?请输入开发机的内网 IPv4 地址}
[[ $source_ip =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}$ ]] || exit 2
read -r type key comment
[[ $type == ssh-ed25519 && $key =~ ^[A-Za-z0-9+/]+=*$ ]] || exit 2
printf '%s %s\n' "$type" "$key" | ssh-keygen -l -f - >/dev/null
entry="$HOME/.local/bin/cocos-build-mcp"
keys="$HOME/.ssh/authorized_keys"
[[ $HOME =~ ^/Users/[a-zA-Z0-9._-]+$ ]] || exit 2
mkdir -p "$HOME/.local/bin" "$HOME/.ssh"
[[ ! -L $entry && ! -L $keys ]] || exit 2
if [[ -e $entry ]] && ! grep -Fqx '# cocos-build-lan forced command' "$entry"; then
  echo '入口已被占用' >&2
  exit 1
fi
cat >"$entry" <<'ENTRY'
#!/bin/sh
# cocos-build-lan forced command
unset COCOS_BUILD_LAN_DATA_ROOT
exec "$HOME/Library/Application Support/dev.lan-toolkit.lan-toolkit/f283347b-6699-4940-911e-e41d968937f3/mcp-stdio" --mcp-stdio
ENTRY
chmod 0700 "$entry" "$HOME/.ssh"
touch "$keys"
chmod 0600 "$keys"
line="restrict,from=\"$source_ip\",command=\"$entry\" $type $key cocos-build-mcp"
if grep -Fqx "$line" "$keys"; then exit 0; fi
if grep -Fq "$key" "$keys"; then echo '该密钥已有其他授权，请另用专用密钥' >&2; exit 1; fi
printf '\n%s\n' "$line" >> "$keys"
echo '已安装 MCP 专用公钥'

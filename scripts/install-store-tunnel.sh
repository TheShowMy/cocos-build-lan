#!/bin/bash
set -euo pipefail
umask 077
export PATH="$HOME/.local/bin:$HOME/.local/opt/node-v24.24.0-darwin-arm64/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
label=com.tsixi.cocos-preview-store
dir="$HOME/Library/LaunchAgents"
file="$dir/$label.plist"
mkdir -p "$dir" "$HOME/Library/Logs"
test -s "$HOME/.ssh/id_cbl_store"
test -s "$HOME/.ssh/cbl_store_hosts"
ssh-keygen -lf "$HOME/.ssh/cbl_store_hosts" | grep -F 'SHA256:2bVHXdEq5ePrtvmgSzJbJFyoBdUCzVCtyuEKV/yblQI' >/dev/null
node - "$file" "$label" <<'NODE'
const fs = require('node:fs');
const [file,label] = process.argv.slice(2);
const home=process.env.HOME;
const args=['/usr/bin/ssh','-NT','-F','/dev/null','-o','BatchMode=yes','-o','IdentitiesOnly=yes',
  '-o','ExitOnForwardFailure=yes','-o','StrictHostKeyChecking=yes','-o','UserKnownHostsFile='+home+'/.ssh/cbl_store_hosts',
  '-o','ServerAliveInterval=15','-o','ServerAliveCountMax=3','-o','ConnectTimeout=8',
  '-i',home+'/.ssh/id_cbl_store','-L','127.0.0.1:18333:127.0.0.1:8333','cblstore@192.168.2.15'];
const str=value=>'<string>'+value.replaceAll('&','&amp;').replaceAll('<','&lt;')+'</string>';
fs.writeFileSync(file,'<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>'+
  '<key>Label</key>'+str(label)+'<key>ProgramArguments</key><array>'+args.map(str).join('')+'</array>'+
  '<key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>15</integer>'+
  '<key>StandardErrorPath</key>'+str(home+'/Library/Logs/cocos-preview-store.log')+'</dict></plist>');
NODE
plutil -lint "$file"
domain="gui/$(id -u)"
launchctl bootout "$domain/$label" 2>/dev/null || true
launchctl bootstrap "$domain" "$file"
for attempt in {1..15}; do
  result="$(curl -s -o /dev/null --max-time 3 -w '%{http_code}' http://127.0.0.1:18333/cocos-preview/ || true)"
  if [[ $result = 403 ]]; then echo 'OSS 隧道就绪，匿名访问已拒绝'; exit 0; fi
  sleep 1
done
echo '未能确认 SSH 转发，请检查 ~/Library/Logs/cocos-preview-store.log' >&2
exit 1

#!/bin/bash
set -euo pipefail
[[ $(uname -sm) = 'Darwin arm64' && $(id -u) != 0 ]] || { echo '需要 Apple 芯片 Mac 上的构建用户' >&2; exit 1; }
export PATH="$HOME/.local/bin:$HOME/.local/opt/node-v24.24.0-darwin-arm64/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
command -v node >/dev/null
command -v npx >/dev/null
tag=${1:-latest}
[[ $tag =~ ^(probe|latest|next|[0-9]+\.[0-9]+\.[0-9]+)$ ]] || exit 2
label=com.tsixi.cocos-build-lan
dir="$HOME/Library/LaunchAgents"
file="$dir/$label.plist"
app="$HOME/Applications/Cocos Build LAN.app"
umask 077
mkdir -p "$dir" "$HOME/Library/Logs" "$HOME/Applications"
[[ ! -L "$file" && ! -L "$app" ]] || exit 1

# Keep the same visible Local Network identity across npm upgrades (Apple TN3179).
# The agent has no UI or update logic. It remains the parent of the npx process.
if [[ ! -e "$app" ]]; then
  stage=$(mktemp -d "$HOME/Applications/.cbl.XXXXXXXX")
  bundle="$stage/Cocos Build LAN.app"
  mkdir -p "$bundle/Contents/MacOS"
  cat > "$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>$label</string>
<key>CFBundleName</key><string>Cocos Build LAN</string>
<key>CFBundleExecutable</key><string>Cocos Build LAN</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSUIElement</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>访问内网 npm 和 Git，构建并发布游戏预览。</string>
</dict></plist>
PLIST
  xcrun clang -Os -Wall -Werror -x c - -o "$bundle/Contents/MacOS/Cocos Build LAN" <<'C'
#include <errno.h>
#include <spawn.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
extern char **environ;
int main(int argc, char **argv) {
    char *probe[] = {"/usr/bin/curl", "-fsS", "--max-time", "5", "-o", "/dev/null",
                     "http://192.168.2.33:4873/-/ping", NULL};
    char *build[] = {"/usr/bin/caffeinate", "-is", "npx", "--yes", "--prefer-online",
                     "--registry=http://192.168.2.33:4873", argv[1], "--no-tui", "--enable-mcp", NULL};
    const char *prefix = "@tsixi/cocos-build-lan@";
    char **args = argc == 2 && !strncmp(argv[1], prefix, strlen(prefix)) ? build : probe;
    pid_t child;
    int status;
    if (posix_spawn(&child, args[0], NULL, NULL, args, environ)) return 1;
    while (waitpid(child, &status, 0) < 0) if (errno != EINTR) return 1;
    if (args == probe && status) sleep(15);
    return WIFEXITED(status) ? WEXITSTATUS(status) : 1;
}
C
  codesign --sign - "$bundle"
  mv "$bundle" "$app"
  rmdir "$stage"
fi
codesign --verify --strict -R="identifier \"$label\"" "$app"
if [[ $tag = probe ]]; then
  open -n "$app"
  exit 0
fi
node - "$tag" "$file" "$label" "$app" <<'NODE'
const fs = require('fs');
const [tag,file,label,app] = process.argv.slice(2);
const args = [app+'/Contents/MacOS/Cocos Build LAN','@tsixi/cocos-build-lan@'+tag];
const str = value => '<string>'+value.replaceAll('&','&amp;').replaceAll('<','&lt;')+'</string>';
const log = str(process.env.HOME+'/Library/Logs/cocos-build-lan.log');
fs.writeFileSync(file,'<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>'+
  '<key>Label</key>'+str(label)+'<key>ProgramArguments</key><array>'+args.map(str).join('')+'</array>'+
  '<key>AssociatedBundleIdentifiers</key>'+str(label)+
  '<key>WorkingDirectory</key>'+str(process.env.HOME)+
  '<key>EnvironmentVariables</key><dict><key>PATH</key>'+str(process.env.PATH)+
  '<key>npm_config_fetch_retries</key><string>1</string></dict>'+
  '<key>Umask</key><integer>63</integer><key>RunAtLoad</key><true/><key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>'+
  '<key>ThrottleInterval</key><integer>30</integer><key>ExitTimeOut</key><integer>20</integer>'+
  '<key>StandardErrorPath</key>'+log+'</dict></plist>');
NODE
plutil -lint "$file"
domain="gui/$(id -u)"
if launchctl print "$domain/$label" >/dev/null 2>&1; then
  launchctl bootout "$domain/$label"
  for attempt in {1..100}; do
    launchctl print "$domain/$label" >/dev/null 2>&1 || break
    sleep 0.25
  done
  if launchctl print "$domain/$label" >/dev/null 2>&1; then
    echo '旧服务仍未退出，停止安装' >&2
    exit 1
  fi
fi
launchctl bootstrap "$domain" "$file"
launchctl print "$domain/$label" | head -n 10 || true

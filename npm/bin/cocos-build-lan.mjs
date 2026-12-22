#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { createRequire } from 'node:module';
import { dirname, join } from 'node:path';

const require = createRequire(import.meta.url);
const meta = require('../package.json');
const platform = meta.name + '-' + process.platform + '-' + process.arch;
if (!Object.hasOwn(meta.optionalDependencies, platform)) {
  console.error('cocos-build-lan 支持 macOS ARM64 和 Windows x64。');
  process.exit(1);
}
let executable;
try {
  const manifest = require.resolve(platform + '/package.json');
  if (require(manifest).version !== meta.version) throw new Error('version mismatch');
  executable = join(dirname(manifest), 'runtime', 'cocos-build-lan-server' + (process.platform === 'win32' ? '.exe' : ''));
} catch {
  console.error('缺少同版本平台包 ' + platform + '@' + meta.version + '，请使用内网 npm 仓库并启用 optionalDependencies。');
  process.exit(1);
}
// Ctrl+C is delivered to the foreground group. Rust owns TUI confirmation.
process.on('SIGINT', () => {});
if (process.platform === 'win32') process.on('SIGBREAK', () => {});
const child = spawn(executable, process.argv.slice(2), {
  stdio: 'inherit', env: { ...process.env, COCOS_BUILD_LAN_NODE_EXE: process.execPath },
});
if (process.platform !== 'win32') {
  for (const signal of ['SIGTERM','SIGHUP']) process.on(signal, () => child.kill(signal));
}
child.on('error', error => { console.error('启动失败：' + error.message); process.exitCode = 1; });
child.on('exit', status => { process.exitCode = status ?? 1; });

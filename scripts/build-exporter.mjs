// Build the exact 0.1.2 sources in an isolated directory. Keep the game checkout untouched.
import { execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import { resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const dir = resolve(root, 'target/export-config-src');
const game = process.env.COCOS_EXPORT_SOURCE;
if (!game) throw new Error('COCOS_EXPORT_SOURCE 必须指向包含 rust/export_config 的 ddt2Core 克隆');
const revision = 'f30fece60cccbec5575a144f3a8e8abda6aac215';
for (const file of ['Cargo.toml','Cargo.lock','config/image_path_map.json','src/main.rs','src/image_path.rs']) {
  let src = execFileSync('git', ['-C', game, 'show', revision + ':rust/export_config/' + file], { encoding: 'utf8' });
  if (file === 'Cargo.toml') src += '\n[workspace]\n';
  if (file === 'src/main.rs') {
    if (!src.includes('path.join("python/exportConfig.py").is_file()')) throw new Error('导出器目录校验已变化');
    src = src.replaceAll('python/exportConfig.py', 'python/config/channel.json');
  }
  mkdirSync(dirname(resolve(dir, file)), {recursive: true});
  writeFileSync(resolve(dir, file), src);
}
const target = process.argv[2];
const args = target ? ['xwin','build','--target',target] : ['build'];
execFileSync('cargo', [...args, '--release', '--locked', '--target-dir', resolve(root, 'target')], {cwd:dir, stdio:'inherit'});

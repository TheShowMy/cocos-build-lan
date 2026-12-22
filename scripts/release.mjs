import { execFileSync, spawnSync } from 'node:child_process';
import { cpSync, mkdirSync, readFileSync, rmSync, readdirSync, writeFileSync, chmodSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { resolve } from 'node:path';

const root = fileURLToPath(new URL('../', import.meta.url));
process.chdir(root);
const meta = JSON.parse(readFileSync('npm/package.json'));
const registry = meta.publishConfig.registry;
const [action, requested] = process.argv.slice(2);
const platform = process.platform + '-' + process.arch;
const target = requested || platform;
const packages = Object.keys(meta.optionalDependencies);
const run = (bin, args, capture = false) => execFileSync(bin, args, {
  encoding:'utf8', stdio: capture ? ['ignore','pipe','inherit'] : 'inherit',
  shell: process.platform === 'win32' && ['pnpm','npm'].includes(bin),
});
const npm = (...args) => run('npm',[...args,'--registry',registry],true).trim();
const json = (name, data) => writeFileSync(name,JSON.stringify(data,null,2) + '\n');
const digest = file => 'sha512-' + createHash('sha512').update(readFileSync(file)).digest('base64');
const tarball = name => './dist/' + name.slice(1).replace('/', '-') + '-' + meta.version + '.tgz';

function pack(dir, required) {
  const [info] = JSON.parse(npm('pack','./'+dir,'--json','--pack-destination','dist','--ignore-scripts'));
  const paths = info.files.map(f => f.path);
  if (info.size >= 50*1024*1024 || !required.every(path => paths.includes(path))
    || paths.some(p => /(^|\/)(config|logs|preps|\.git)\/|tool-settings|runtime_state|active\.json|\.env/.test(p))) {
    throw new Error('包体或文件检查失败 ' + dir);
  }
  console.log(info.filename,info.size,info.integrity);
}

function build() {
  const name = meta.name + '-' + target;
  if (meta.optionalDependencies[name] !== meta.version ||
      !readFileSync('Cargo.toml','utf8').includes('version = "' + meta.version + '"')) throw new Error('平台或版本不符');
  const cross = target !== platform;
  if (cross && !(platform === 'darwin-arm64' && target === 'win32-x64')) throw new Error('不支持此交叉编译');
  const triple = 'x86_64-pc-windows-msvc';
  const ext = target === 'win32-x64' ? '.exe' : '';
  const server = 'cocos-build-lan-server' + ext;
  const exporter = 'export_config' + ext;
  const out = 'target/' + (cross ? triple+'/' : '') + 'release';
  const web = 'target/dx/cocos-build-lan/release/web/public';
  if (action === 'build') {
    run('pnpm',['--dir','crates/tool-app/editor','install','--frozen-lockfile']);
    run('pnpm',['--dir','crates/tool-app/editor','run','build']);
    rmSync(web,{force:true,recursive:true});
    run('dx',['build','--release','--package','cocos-build-lan-app','--debug-symbols','false']);
    run(process.execPath,['scripts/build-exporter.mjs',...(cross ? [triple] : [])]);
    run('cargo',[...(cross ? ['xwin','build','--target',triple] : ['build']),'--release','--locked','-p','cocos-build-lan-server']);
  }
  if (!cross && (run(resolve(out,server),['--version'],true).trim() !== 'cocos-build-lan ' + meta.version ||
      run(resolve(out,exporter),['--version'],true).trim() !== 'export_config 0.1.2')) throw new Error('二进制版本不符');
  const dir = 'dist/' + target;
  for (const folder of [dir,'dist/npm']) {
    rmSync(folder,{force:true,recursive:true});
    mkdirSync(folder,{recursive:true});
  }
  const [os,cpu] = target.split('-');
  json(dir+'/package.json',{name,version:meta.version,os:[os],cpu:[cpu],files:['runtime'],license:'UNLICENSED',
    dependencies:meta.dependencies,publishConfig:meta.publishConfig});
  mkdirSync(dir+'/runtime/scripts',{recursive:true});
  for (const file of [server,exporter]) {
    cpSync(out+'/'+file,dir+'/runtime/'+file);
    if (!ext) chmodSync(dir+'/runtime/'+file,0o755);
  }
  cpSync(web,dir+'/runtime/web',{recursive:true});
  for (const f of readdirSync('crates/tool-server/scripts')) {
    if (f !== 'package.json' && /\.(cjs|json)$/.test(f)) cpSync('crates/tool-server/scripts/'+f,dir+'/runtime/scripts/'+f);
  }
  cpSync('npm/bin','dist/npm/bin',{recursive:true});
  cpSync('README.md','dist/npm/README.md');
  json('dist/npm/package.json',meta);
  pack(dir,['runtime/'+server,'runtime/'+exporter,'runtime/web/index.html','runtime/scripts/ast_obfuscate.cjs']);
  pack('dist/npm',['bin/cocos-build-lan.mjs']);
}

function publishedIntegrity(name) {
  const info = spawnSync('npm', ['view',name+'@'+meta.version,'dist.integrity','--json','--prefer-online','--registry',registry],
    {encoding:'utf8',shell:process.platform==='win32'});
  const result = JSON.parse(info.stdout || '{}');
  if (info.status === 0 && typeof result==='string') return result;
  if (result?.error?.code==='E404') return null;
  throw new Error('不能核实已发布版本 '+name);
}
function publish() {
  const names = [...packages,meta.name];
  const hashes = new Map(names.map(name => [name,digest(tarball(name))]));
  const verify = (name,tag) => {
    const remote = JSON.parse(npm('view',name+'@'+tag,'version','dist.integrity','--json','--prefer-online'));
    if (remote.version !== meta.version || remote['dist.integrity'] !== hashes.get(name)) throw new Error(tag+' 候选不一致 '+name);
  };
  const published = new Map();
  for (const name of names) {
    if (action==='latest') verify(name,'next');
    else {
      const existing = publishedIntegrity(name);
      if (existing && existing!==hashes.get(name)) throw new Error('同版本包内容不同，请增加版本号 '+name);
      published.set(name, existing);
    }
  }
  for (const name of names) {
    if (action === 'next' && !published.get(name)) {
      console.log(npm('publish',tarball(name),'--tag','next'));
    } else console.log(npm('dist-tag','add',name+'@'+meta.version,action));
    verify(name,action);
  }
}

if (['build','pack'].includes(action)) build();
else if (['next','latest'].includes(action)) publish();
else throw new Error('node scripts/release.mjs build|pack [darwin-arm64|win32-x64] 或 next|latest');

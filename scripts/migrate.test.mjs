import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { collect, install, plan } from './migrate.mjs';

const read = path => JSON.parse(fs.readFileSync(path,'utf8'));
const data = 'data/cocos-build';
const write = (dir,name,obj) => {
  fs.mkdirSync(dir,{recursive:true});
  fs.writeFileSync(join(dir,name),typeof obj==='string'?obj:JSON.stringify(obj));
};
function fixture(t) {
  const root=fs.mkdtempSync(join(tmpdir(),'cbl-migration-'));
  t.after(()=>fs.rmSync(root,{recursive:true,force:true}));
  const src=join(root,'source'), old=join(root,'old'), dest=join(root,'target');
  const business={git_username:'git-user',git_password:'git-secret'};
  const repo='https://example.org/a.git';
  const bot={id:'bot',name:'notice',apiKey:'https://open.feishu.cn/open-apis/bot/v2/hook/private-key'};
  write(join(src,'config'),'tool-settings.json',{business});
  write(join(src,data),'settings.json',{
    engines:[{name:'Creator 3.8.8',path:'D:\\windows\\3.8.8\\CocosCreator.exe'}],
    projects:[{id:'p',name:'Red',engineName:'Creator 3.8.8',gitUrl:repo}],
    taskGroups:[{id:'group',name:'group',projectId:'p',branch:'main',schemes:[{id:'s',name:'release',branch:'main',taskIds:['t']}]}],
    packageTasks:[{id:'t',group:'group',name:'red',taskGroupId:'group',progress:89,lastError:'history',enableObfuscation:true,preBuildActions:[{kind:'single',prepProjectId:'one'}]}],
    feishuBots:[bot],
  });
  write(join(src,data),'runtime_state.json',{history:true});
  write(join(src,data,'logs'),'old.log','history');
  const legacy=read(new URL('../examples/config-export-prep.json',import.meta.url));
  write(join(src,data,'preps'),'prep_one.json',{...legacy.prep,id:'one',createTime:'today'});
  for(const f of legacy.files) write(join(src,data,'preps/prep_one'),f.path,f.content);
  write(join(src,data,'preps'),'prep_two.json',{name:'custom',id:'two',createTime:'today'});
  write(join(src,data,'preps/prep_two'),'lib.py','print("keep")');
  write(join(src,data,'preps/prep_two/data'),'cache.json','history');
  write(join(src,data,'preps/prep_two/.git'),'config','history');
  write(join(old,'config'),'tool-settings.json',{business:{...business,
    projects:[{id:'q',name:'Red',slug:'red',engine_id:'e',origin_url:'https://example.org/test.git',upstream_url:repo}],
    engines:[{id:'e',name:'Creator 3.8.8',version:'3.8.8'}]}});
  write(old,'buildConfig_web-mobile.json',{platform:'web-mobile',packages:{'web-mobile-build':{publishPath:'C:\\publish'}}});
  const preview=join(old,'data/game-preview-tool');
  write(preview,'web-settings.json',{autoBuild:{enabled:true,time:'02:30'},feishuBots:[bot,{id:'pre',name:'preview',apiKey:bot.apiKey+'-2'}]});
  write(preview,'version-lines.json',[{id:'v',name:'1.0.0',projectId:'q',status:'frozen'}]);
  write(preview,'environments.json',[{id:'env',projectId:'q',versionLineId:'v',name:'red',configName:'dev158',version:'1.0',resVersion:19,branch:'main',lastBuildTaskId:'history',buildDir:'C:\\old'}]);
  write(preview,'build-tasks.json',{history:true});
  return {f:collect('formal',src),p:collect('preview',old),dest,map:{engines:{'3.8.8':process.execPath}}};
}

test('merges matching repositories, strips runtime, keeps only scripts and disables scheduling',t=>{
  const {f,p,dest,map}=fixture(t);
  assert.doesNotMatch(JSON.stringify([f,p]),/history/);
  const result=plan(f,p,map,dest);
  assert.deepEqual(result.report.problems,[]);
  assert.doesNotMatch(JSON.stringify(result.report),/private-key|git-user|git-secret/);
  assert.equal(result.report.counts.projects,1);
  assert.equal(result.report.counts.bots,2);
  assert.equal(result.settings.feishuBots[1].previewOnly,true);
  assert.equal(result.preps[0].meta.runner,'exportConfig');
  assert.equal(result.preps[0].files.length,0);
  assert.equal(result.preps[1].files.length,1);
  assert.equal(result.preview.catalog.enabled,false);
  assert.equal(result.preview.catalog.lines[0].frozen,true);
  assert.equal(result.preview.catalog.lines[0].projectId,'p');
  assert.equal(result.preview.catalog.environments[0].configBranch,'master');
  assert.equal(result.preview.resourceSeeds['red/1.0.0/red'],19);
  assert.equal(result.settings.packageTasks[0].enableObfuscation,true);
  assert.equal(fs.existsSync(dest),false);
  install(result,dest);
  assert.throws(()=>install(result,dest),/DESTINATION_EXISTS/);
  assert.equal(fs.existsSync(join(dest,data,'runtime_state.json')),false);
  assert.equal(fs.existsSync(join(dest,data,'preps/prep_two/lib.py')),true);
  assert.equal(fs.existsSync(join(dest,data,'preps/prep_one/main.py')),false);
  assert.equal(read(join(dest,data,'preps/prep_one.json')).path,join(dest,data,'preps/prep_one'));
  assert.doesNotMatch(fs.readFileSync(join(dest,data,'preview.json'),'utf8'),/private-key|history|git-secret/);
  assert.equal(fs.statSync(join(dest,'config/tool-settings.json')).mode&0o077,0);
});
test('rejects conflicting credentials, broken references, duplicate scopes and unresolved Windows paths',t=>{
  const {f,p,dest,map}=fixture(t);
  p.credentials.git_password='another';
  p.web.feishuBots[0].apiKey+='a';
  f.settings.packageTasks[0].buildArgsJson=JSON.stringify({path:'D:\\package'});
  f.settings.taskGroups[0].schemes[0].taskIds.push('missing');
  p.environments.push({...p.environments[0],id:'other'});
  const result=plan(f,p,map,dest);
  const text=JSON.stringify(result.report);
  for(const pattern of [/GIT_CREDENTIAL_CONFLICT/,/FEISHU_CONFLICT/,/WINDOWS_PATH/,/SCHEME_TASK/,/DUPLICATE_PATH/]) assert.match(text,pattern);
  assert.doesNotMatch(text,/private-key|git-user|git-secret|another/);
  assert.throws(()=>install(result,dest),/PREFLIGHT_FAILED/);
  assert.equal(fs.existsSync(dest),false);
});
test('untrusted paths and repository credentials fail closed',t=>{
  const {f,p,dest,map}=fixture(t);
  f.preps[1].files.push(['../../overwrite','']);
  assert.throws(()=>plan(f,p,map,dest),/PREP_PATH/);
  p.projects[0].origin_url='http://user:password@example.org/a.git';
  assert.throws(()=>plan(f,p,map,dest),/CREDENTIAL_IN_URL/);
});

test('maps canonical Git URLs and removes the legacy server switch password and push',t=>{
  const {f,p,dest,map}=fixture(t);
  map.gitSuffixOrigins=['https://example.org'];
  f.settings.packageTasks[0].assetRepoUrl='https://example.org/assets/';
  f.settings.packageTasks[0].codeRepoUrl='https://example.org/code.git';
  p.projects[0].upstream_url='https://example.org/a';
  p.projects[0].origin_url='https://example.org/preview.git/';
  const prep=f.preps[1];
  prep.meta.params=['sever','path','version'].map(name=>({name}));
  const script=[
    'from urllib.parse import quote',
    'GIT_USERNAME = "git-user"',
    'GIT_PASSWORD = "git-secret"',
    'def build():',
    '    if changed:',
    "        subprocess.run(['git', 'commit', '-m', 'switch'])",
    "        if origin_url.startswith('https://'):",
    '            auth_url = quote(GIT_PASSWORD)',
    '        else:',
    '            auth_url = origin_url',
    "        subprocess.run(['git', 'push', auth_url], check=True)",
  ].join('\r\n');
  prep.files=[['lib.py',Buffer.from(script).toString('base64')]];
  const result=plan(f,p,map,dest);
  assert.deepEqual(result.report.problems,[]);
  assert.equal(result.settings.projects.length,1);
  assert.equal(result.settings.packageTasks[0].assetRepoUrl,'https://example.org/assets.git');
  assert.equal(result.settings.packageTasks[0].codeRepoUrl,'https://example.org/code.git');
  assert.equal(result.preview.catalog.projects[0].origin,'https://example.org/preview.git');
  assert.equal(result.preps[1].meta.runner,'pythonPushAsset');
  const migrated=result.preps[1].files[0][1].toString();
  assert.match(migrated,/subprocess\.run\(\['git', 'commit'/);
  assert.doesNotMatch(migrated,/git-secret|git-user|GIT_PASSWORD|auth_url|'push'/);
  prep.files=[['lib.py',Buffer.from(script.replace('git-secret','different')).toString('base64')]];
  assert.throws(()=>plan(f,p,map,dest),/PREP_CREDENTIAL_CONFLICT/);
});

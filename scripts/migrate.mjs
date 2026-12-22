// One-shot migration. Source mode writes a private bundle to an SSH pipe.
// Destination mode emits only counts, identifiers and actionable diagnostics.
import fs from 'node:fs';
import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { createHash, randomUUID } from 'node:crypto';
import { pathToFileURL } from 'node:url';

const { join, resolve, dirname } = path;
const read = p => JSON.parse(fs.readFileSync(p, 'utf8').replace(/^\uFEFF/, ''));
const digest = s => createHash('sha256').update(s).digest('hex').slice(0, 24);
const safe = s => typeof s === 'string' && /^[\p{L}\p{N}_-][\p{L}\p{N}_.-]{0,95}$/u.test(s) && !s.endsWith('.');
const check = (ok, code) => { if (!ok) throw new Error(code); };
const select = (o, keys) => Object.fromEntries(keys.map(k => [k, o[k]]));
const privateDirs = new Set(['data', '.git', '.venv', '__pycache__', 'node_modules', 'logs', 'cache', 'target', 'build', 'dist']);
const roleIds = {formal:'f283347b-6699-4940-911e-e41d968937f3',preview:'743421dc-e50a-456b-a869-92b1bffea8d3'};

function files(dir, prefix = '') {
  const result = [];
  for (const ent of fs.readdirSync(dir, {withFileTypes:true})) {
    if (privateDirs.has(ent.name) || /^(?:\.env|\.DS_Store|uv.lock)|\.(log|pyc|pyo|pem|key|exe|dll|pdb)$/i.test(ent.name)) continue;
    check(!ent.isSymbolicLink(), 'PREP_SYMLINK');
    const name = prefix + ent.name;
    if (ent.isDirectory()) result.push(...files(join(dir,ent.name),name+'/'));
    else if (ent.isFile()) result.push([name,fs.readFileSync(join(dir,ent.name),'base64')]);
  }
  return result;
}
export function collect(role, root, templates = root) {
  check(Object.hasOwn(roleIds,role), 'ROLE');
  const marker = join(root,'tool.json');
  if (fs.existsSync(marker)) check(read(marker).tool_id === roleIds[role], 'WRONG_MACHINE');
  const machine = read(join(root,'config','tool-settings.json')).business;
  const credentials = select(machine,['git_username','git_password']);
  if (role === 'formal') {
    const dir = join(root,'data','cocos-build');
    const settings = read(join(dir,'settings.json'));
    if (!credentials.git_password && settings.gitConfig?.password) {
      credentials.git_username=settings.gitConfig.username;
      credentials.git_password=settings.gitConfig.password;
    }
    delete settings.gitConfig;
    for (const task of settings.packageTasks??[]) {
      for (const key of ['progress','status','stepLabel','lastError','lastLogPath','startedAt','finishedAt','cancelingAtUnixSecs']) delete task[key];
    }
    const preps = [];
    const source = join(dir,'preps');
    for (const file of fs.existsSync(source)?fs.readdirSync(source):[]) {
      if (!/^prep_[^/]+\.json$/.test(file)) continue;
      const meta = read(join(source,file));
      check(safe(meta.id) && file==='prep_'+meta.id+'.json', 'PREP_ID');
      const base = join(source,'prep_'+meta.id);
      check(!fs.lstatSync(base).isSymbolicLink(),'PREP_SYMLINK');
      delete meta.path;
      preps.push({meta,files:files(base)});
    }
    return {role,credentials,settings,preps};
  }
  const dir = join(root,'data','game-preview-tool');
  const projects = machine.projects.map(p=>{
    const filename=p.build_template_path || 'buildConfig_web-mobile.json';
    const location=resolve(templates,filename);
    check(path.extname(location)==='.json','TEMPLATE_TYPE');
    const build=read(location);
    check(build.platform==='web-mobile' && build.packages?.['web-mobile-build'],'TEMPLATE');
    build.buildPath='${buildPath}';
    delete build.packages['web-mobile-build'].publishPath;
    return {...select(p,['id','name','slug','engine_id','origin_url','upstream_url','test_infra_branch']),
      template:{build,injection:p.online_config_injection??null}};
  });
  const legacy=read(join(dir,'web-settings.json'));
  const lines=read(join(dir,'version-lines.json')).map(l=>select(l,['id','projectId','name','baseVersion','status']));
  const environments=read(join(dir,'environments.json')).map(e=>select(e,['id','projectId','versionLineId','name','branch','configName','configBranch','version','resVersion','remark']));
  return {role,credentials,projects,engines:machine.engines,lines,environments,web:select(legacy,['autoBuild','feishuBots'])};
}

function canonical(url) {
  if (/^git@[^/\s]+:/.test(url)) return url.replace(/\.git$/,'');
  const u=new URL(url);
  check(['http:','https:','ssh:'].includes(u.protocol)&&!u.password&&(!u.username||u.protocol==='ssh:')&&!u.search&&!u.hash,'CREDENTIAL_IN_URL');
  return u.href.replace(/\/$/,'').replace(/\.git$/,'');
}

function unique(list, field, label, problems) {
  const seen = new Set();
  list.forEach((v,i)=>{
    const name=v[field]?.toLowerCase();
    if (!name || seen.has(name)) problems.push(label+' #'+(i+1));
    seen.add(name);
  });
}

function inspectWindows(value, mapping, issues, location) {
  if (typeof value==='string') {
    if (/^[\s]*[\[{]/.test(value)) {
      let inner;
      try { inner=JSON.parse(value); } catch { /* user-defined string */ }
      if (inner) return JSON.stringify(inspectWindows(inner,mapping,issues,location));
    }
    for (const [src,target] of Object.entries(mapping)) value=value.replaceAll(src,target);
    if (/(?:^|[ "'=])[A-Za-z]:[\\/]|\.exe\b|\.bat\b|\.cmd\b|powershell(?:\.exe)?\b|\\\\[^\s\\]+\\/.test(value)) issues.add(location);
    return value;
  }
  if (Array.isArray(value)) return value.map((v,i)=>inspectWindows(v,mapping,issues,location+'['+i+']'));
  if (value && typeof value==='object') {
    for (const key of Object.keys(value)) value[key]=inspectWindows(value[key],mapping,issues,location);
  }
  return value;
}

export function plan(formal, preview, mapping, destination) {
  check(formal.role==='formal' && preview.role==='preview','ROLE_ORDER');
  const problems=[], warnings=new Set(), engineMap=[], projectMap=[], prepMap=[];
  const settings=structuredClone(formal.settings);
  preview=structuredClone(preview);
  const gitOrigins=new Set();
  const gitUrl=value=>{
    canonical(value);
    if (!/^https?:/.test(value)) return value;
    const origin=new URL(value).origin;
    gitOrigins.add(origin);
    return mapping.gitSuffixOrigins?.includes(origin) ? value.replace(/\/?$/,'').replace(/(\.git)?$/,'.git') : value;
  };
  for (const p of settings.projects??[]) p.gitUrl=gitUrl(p.gitUrl);
  for (const t of settings.packageTasks??[]) {
    for (const key of ['assetRepoUrl','codeRepoUrl']) if(t[key]) t[key]=gitUrl(t[key]);
  }
  for(const p of preview.projects) {
    p.upstream_url=gitUrl(p.upstream_url);
    p.origin_url=gitUrl(p.origin_url);
  }
  settings.projects??=[]; settings.engines??=[]; settings.taskGroups??=[]; settings.packageTasks??=[]; settings.feishuBots??=[];
  const grouped = new Map();
  function engine(e,role) {
    const row = [e.version,e.name,e.path,e.install_path].join(' ');
    const version = row.match(/\d+\.\d+\.\d+/)?.[0];
    const local = mapping.engines?.[role+':'+e.name]??mapping.engines?.[version];
    const matched=!!(local && path.isAbsolute(local) && fs.existsSync(local.endsWith('.app')?join(local,'Contents/MacOS/CocosCreator'):local));
    if (!matched) {
      problems.push('ENGINE_PATH '+role+' #'+(engineMap.length+1));
    }
    const key=e.name.trim().toLowerCase();
    const previous=grouped.get(key);
    if (previous && (previous.path!==local || previous.version!==version)) problems.push('ENGINE_CONFLICT #'+(engineMap.length+1));
    if (!previous) grouped.set(key,{name:e.name,path:local,version});
    engineMap.push({role,version,matched,merged:Boolean(previous)});
    return grouped.get(key).name;
  }
  for (const e of settings.engines) engine(e,'formal');
  const engines=new Map(preview.engines.map(e=>[e.id,engine(e,'preview')]));
  settings.engines=[...grouped.values()].map(e=>select(e,['name','path']));
  const projectIds=new Map();
  const templates=[];
  const catalog={revision:1,projects:[],lines:[],environments:[],enabled:false,time:preview.web.autoBuild?.time??'',botIds:[]};
  for (const [index,p] of preview.projects.entries()) {
    const url=canonical(p.upstream_url);
    canonical(p.origin_url);
    const matches=settings.projects.filter(x=>canonical(x.gitUrl)===url);
    const id=mapping.projects?.[p.id];
    let target=id?matches.find(x=>x.id===id):matches[0];
    if (id&&!target || !id&&matches.length>1) problems.push('PROJECT_MAPPING #'+(index+1));
    const engineName=engines.get(p.engine_id);
    if (!engineName || target && target.engineName!==engineName) problems.push('PROJECT_ENGINE #'+(index+1));
    const merged=Boolean(target);
    if (!target) {
      target={id:p.id,name:p.name,gitUrl:p.upstream_url,engineName,workspaceDirKey:digest(p.id).slice(0,12)};
      settings.projects.push(target);
    }
    check(safe(target.id)&&safe(p.slug),'PROJECT_PATH');
    projectIds.set(p.id,target.id);
    projectMap.push({source:p.id,target:target.id,merged});
    catalog.projects.push({projectId:target.id,slug:p.slug,origin:p.origin_url,infraBranch:p.test_infra_branch||'test-infra'});
    templates.push([digest(target.id)+'.json',p.template]);
  }
  for (const [i,p] of settings.projects.entries()) {
    canonical(p.gitUrl);
    if(!settings.engines.some(e=>e.name===p.engineName)) problems.push('ENGINE_REFERENCE #'+(i+1));
    p.workspaceDirKey=digest(p.id).slice(0,12);
  }
  unique(settings.projects,'id','PROJECT_ID',problems);
  unique(settings.projects,'name','PROJECT_NAME',problems);
  unique(catalog.projects,'projectId','DUPLICATE_UPSTREAM',problems);
  unique(catalog.projects,'slug','DUPLICATE_SLUG',problems);
  unique(settings.taskGroups,'id','TASK_GROUP_ID',problems);
  unique(settings.packageTasks,'id','TASK_ID',problems);
  const preps=[];
  for (const [i,prep] of formal.preps.entries()) {
    const meta=structuredClone(prep.meta);
    check(safe(meta.id),'PREP_ID');
    meta.path=join(destination,'data/cocos-build/preps','prep_'+meta.id);
    const names=new Set((meta.params??[]).map(p=>p.name));
    const lib=Buffer.from(prep.files.find(([k])=>k==='lib.py')?.[1]??'','base64').toString();
    const candidate=['config_name','build_mode','censor_switch','test_branch','release_branch','censor_branch'].every(x=>names.has(x));
    if (candidate && (/exportConfig\.py|@tsixi\/export-config|export_config/.test(lib) || mapping.exporters?.includes(meta.id))) meta.runner='exportConfig';
    else if (candidate && meta.runner!=='exportConfig' && !mapping.keepPython?.includes(meta.id)) problems.push('REVIEW_EXPORTER #'+(i+1));
    const switchServer=names.has('sever') && names.has('path') && names.has('version')
      && /GIT_PASSWORD\s*=/.test(lib) && /'push', auth_url/.test(lib);
    if (switchServer) meta.runner='pythonPushAsset';
    const output=[];
    if (meta.runner!=='exportConfig') for (const [name,base64] of prep.files) {
      check(!name.includes('\\') && !name.includes(':') && name.split('/').every(x=>x&&!['.','..'].includes(x)&&!privateDirs.has(x)), 'PREP_PATH');
      let bytes=Buffer.from(base64,'base64');
      if (/\.(py|json|yaml|yml|toml|ps1|cmd|bat|js|cjs|mjs)$/i.test(name)) {
        let text=bytes.toString('utf8');
        if (switchServer && name==='lib.py') {
          // Keep channel editing and the original commit. The service pushes to the
          // configured asset remote without embedding a password in source or argv.
          for (const key of ['GIT_USERNAME','GIT_PASSWORD']) {
            const value=text.match(new RegExp('^'+key+String.raw`\s*=\s*["']([^"']+)["']`,'m'))?.[1];
            check(value && value===formal.credentials[key.toLowerCase()],'PREP_CREDENTIAL_CONFLICT');
          }
          text=text.replace(/^GIT_(?:USERNAME|PASSWORD)\s*=.*$/gm,'')
            .replace(/^from urllib\.parse import quote\s*$/gm,'')
            .replace(/^        if origin_url\.startswith\('https:\/\/'\):[^]*?^            auth_url = origin_url\s*$/m,'')
            .replace(/^        subprocess\.run\(\['git', 'push', auth_url\].*$/m,'        # The build service pushes the configured asset repository.');
          check(!/auth_url|GIT_PASSWORD|GIT_USERNAME/.test(text),'REVIEW_SWITCH_SCRIPT');
        }
        check(!/^\s*(?:GIT_PASSWORD|GIT_TOKEN)\s*=\s*['"][^'"]+['"]/m.test(text),'PREP_CREDENTIAL_CONFLICT');
        check(!text.includes('\ufffd'),'PREP_ENCODING');
        bytes=Buffer.from(inspectWindows(text,mapping.paths??{},warnings,'PREP #'+(i+1)));
      }
      if (/\.(ps1|bat|cmd)$/i.test(name)) warnings.add('PREP #'+(i+1));
      check(!formal.credentials.git_password || !bytes.includes(Buffer.from(formal.credentials.git_password)), 'PREP_CREDENTIAL_CONFLICT');
      output.push([name,bytes]);
    }
    prepMap.push({id:meta.id,runner:meta.runner??'python',files:output.length});
    preps.push({meta,files:output});
  }
  for (const [i,g] of settings.taskGroups.entries()) {
    if (!settings.projects.some(p=>p.id===g.projectId)) problems.push('GROUP_PROJECT #'+(i+1));
    unique(g.schemes??[],'id','SCHEME_ID #'+(i+1),problems);
    for (const s of g.schemes??[]) if (s.taskIds.some(id=>!settings.packageTasks.some(t=>t.id===id && t.taskGroupId===g.id))) problems.push('SCHEME_TASK #'+(i+1));
  }
  for (const [i,t] of settings.packageTasks.entries()) {
    for (const url of [t.assetRepoUrl,t.codeRepoUrl]) if (url) canonical(url);
    if (t.taskGroupId?!settings.taskGroups.some(g=>g.id===t.taskGroupId):!settings.projects.some(p=>p.id===t.project?.projectId)) problems.push('TASK_PROJECT #'+(i+1));
    for (const a of [...t.preBuildActions??[],...t.postBuildActions??[]]) {
      for (const target of [a,...a.onMatchTargets??[],...a.onMismatchTargets??[]]) {
        if (target.prepProjectId&&!preps.some(p=>p.meta.id===target.prepProjectId)) problems.push('TASK_PREP #'+(i+1));
      }
    }
  }
  const seen=new Set();
  const resourceSeeds={};
  for (const l of preview.lines) {
    const projectId=projectIds.get(l.projectId);
    check(projectId && safe(l.name) && ['active','frozen'].includes(l.status),'VERSION_LINE');
    const key=projectId+'/'+l.name.toLowerCase();
    if (seen.has(key)) problems.push('DUPLICATE_LINE');
    seen.add(key);
    catalog.lines.push({id:l.id,projectId,name:l.name,baseVersion:l.baseVersion||l.name,frozen:l.status==='frozen'});
  }
  for (const [i,e] of preview.environments.entries()) {
    const l=catalog.lines.find(l=>l.id===e.versionLineId);
    const p=catalog.projects.find(p=>p.projectId===l?.projectId);
    check(p&&l&&projectIds.get(e.projectId)===l.projectId&&safe(e.name)&&safe(e.version),'ENVIRONMENT');
    const scope=[p.slug,l.name,e.name].join('/');
    if (seen.has(scope.toLowerCase())) problems.push('DUPLICATE_PATH #'+(i+1));
    seen.add(scope.toLowerCase());
    if (!e.configName || !e.branch) problems.push('ENVIRONMENT_BRANCH #'+(i+1));
    catalog.environments.push({...select(e,['id','versionLineId','name','version','branch','configName']),configBranch:e.configBranch||'master',remark:e.remark??''});
    resourceSeeds[scope]=e.resVersion??1;
  }
  unique(catalog.lines,'id','LINE_ID',problems);
  unique(catalog.environments,'id','ENVIRONMENT_ID',problems);
  for (const [i,b] of (preview.web.feishuBots??[]).entries()) {
    let bot=settings.feishuBots.find(x=>x.apiKey===b.apiKey);
    if (!bot) {
      const conflict=settings.feishuBots.find(x=>x.id===b.id||x.name===b.name);
      if (conflict && !mapping.separateBots?.includes(b.id)) problems.push('FEISHU_CONFLICT #'+(i+1));
      bot={...b,previewOnly:true};
      if (conflict) {bot.id='preview_'+digest(b.id);bot.name=b.name+'（预览）';}
      settings.feishuBots.push(bot);
    }
    if(!catalog.botIds.includes(bot.id)) catalog.botIds.push(bot.id);
  }
  for (const bot of settings.feishuBots) check(/^https:\/\/open\.feishu\.cn\/open-apis\/bot\/v2\/hook\/[^/?#\s]+$/.test(bot.apiKey),'FEISHU_URL');
  unique(settings.feishuBots,'name','FEISHU_NAME',problems);
  unique(settings.feishuBots,'id','FEISHU_ID',problems);
  const f=formal.credentials, p=preview.credentials;
  if (f.git_password&&p.git_password&&(f.git_password!==p.git_password||f.git_username!==p.git_username)
     && !['formal','preview'].includes(mapping.gitSource)) problems.push('GIT_CREDENTIAL_CONFLICT');
  const credentials=mapping.gitSource==='preview'||!f.git_password?p:f;
  const machine={network:{lan_port:44588},business:{...credentials,git_origins:[...gitOrigins].sort(),workspace_root:mapping.workspaceRoot??''}};
  if (machine.business.workspace_root&&!path.isAbsolute(machine.business.workspace_root)) problems.push('WORKSPACE_PATH');
  for (const name of ['packageTasks','taskGroups','paramDefinitions']) inspectWindows(settings[name],mapping.paths??{},warnings,name);
  for (const [i,[,t]] of templates.entries()) inspectWindows(t,mapping.paths??{},warnings,'TEMPLATE #'+(i+1));
  for (const label of warnings) if (!mapping.reviewed?.includes(label)) problems.push('WINDOWS_PATH '+label);
  const report={engineMap,projectMap,prepMap,counts:{engines:settings.engines.length,projects:settings.projects.length,groups:settings.taskGroups.length,
    tasks:settings.packageTasks.length,schemes:settings.taskGroups.reduce((n,g)=>n+(g.schemes??[]).length,0),parameters:settings.paramDefinitions?.length??0,
    bots:settings.feishuBots.length,lines:catalog.lines.length,frozen:catalog.lines.filter(l=>l.frozen).length,environments:catalog.environments.length},
    sourceScheduleEnabled:Boolean(preview.web.autoBuild?.enabled),targetScheduleEnabled:false,gitConfigured:Boolean(credentials.git_password),problems};
  return {report,settings,machine,preps,templates,preview:{catalog,resourceSeeds}};
}

export function install(plan,root) {
  check(!plan.report.problems.length, 'PREFLIGHT_FAILED');
  check(!fs.existsSync(root),'DESTINATION_EXISTS');
  const stage=root+'.staging-'+randomUUID();
  const write=(p,v)=>{
    fs.mkdirSync(dirname(p),{recursive:true,mode:0o700});
    fs.writeFileSync(p,Buffer.isBuffer(v)?v:JSON.stringify(v,null,2)+'\n',{flag:'wx',mode:0o600});
  };
  try {
    const app=join(stage,'data','cocos-build');
    write(join(stage,'config/tool-settings.json'),plan.machine);
    write(join(app,'settings.json'),plan.settings);
    write(join(app,'preview.json'),plan.preview);
    for (const [name,t] of plan.templates) write(join(app,'preview-templates',name),t);
    for (const {meta,files} of plan.preps) {
      const prep=join(app,'preps','prep_'+meta.id);
      fs.mkdirSync(prep,{recursive:true,mode:0o700});
      write(prep+'.json',meta);
      for (const [name,bytes] of files) write(join(prep,name),bytes);
    }
    fs.renameSync(stage,root);
  } catch (error) {
    fs.rmSync(stage,{force:true,recursive:true});
    throw error;
  }
}

if (process.argv[1]==='-'||pathToFileURL(process.argv[1]).href===import.meta.url) {
  try {
    const [action,a,b,c,d]=process.argv.slice(2);
    if (action==='send-formal') {
      check(process.platform==='win32' && /^[a-zA-Z0-9._-]+@[a-zA-Z0-9.-]+$/.test(a), 'SSH_TARGET');
      const source=b||process.env.COCOS_BUILD_LAN_DATA_ROOT||
        join(process.env.LOCALAPPDATA,'lan-toolkit','lan-toolkit','data',roleIds.formal);
      check(fs.existsSync(join(source,'data','cocos-build','settings.json')),'FORMAL_DATA_ROOT_NOT_FOUND');
      const bundle=Buffer.from(JSON.stringify(collect('formal',source)));
      const hash=createHash('sha256').update(bundle).digest('hex');
      const receiver='set -eu; umask 077; cd "$HOME/transfer-cbl"; f=$(mktemp formal.XXXXXXXX); cat > "$f"; '+
        'echo "' + hash + '  $f" | /usr/bin/shasum -a 256 -c - >/dev/null; mv "$f" formal.json';
      const result=spawnSync(join(process.env.SYSTEMROOT,'System32','OpenSSH','ssh.exe'),
        ['-T','-o','StrictHostKeyChecking=yes',a,receiver],
        {input:bundle,stdio:['pipe','inherit','inherit']});
      check(result.status===0, 'SSH_TRANSFER_FAILED');
      console.log('Configuration transferred.');
    } else if (action==='collect') {
      check(!process.stdout.isTTY, 'SSH_PIPE_REQUIRED');
      process.stdout.write(JSON.stringify(collect(a,resolve(b),c?resolve(c):undefined)));
    } else {
      check(['check','install'].includes(action)&&d,'USAGE');
      const root=resolve(d);
      const result=plan(read(a),read(b),read(c),root);
      console.log(JSON.stringify(result.report,null,2));
      if (result.report.problems.length) process.exitCode=2;
      else if(action==='install') install(result,root);
    }
  } catch (e) {
    console.error('迁移未完成',/^[A-Z_]+$/.test(e.message)?e.message:'请检查输入文件、JSON、路径及权限');
    process.exitCode=1;
  }
}

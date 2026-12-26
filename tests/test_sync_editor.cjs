const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const projectSyncSource=fs.readFileSync('project-sync.js','utf8');
const syncStatus=vm.runInNewContext(projectSyncSource.slice(projectSyncSource.indexOf('const projectSyncLabels='),projectSyncSource.indexOf('const projectSyncEntry='))+';projectSyncText;');
assert.match(syncStatus({phase:'syncing',transfer:{status:'watching',waiting_seconds:12}}),/等待传输启动.*12.*自动重试/);
assert.doesNotMatch(syncStatus({phase:'syncing',transfer:{status:'watching'}}),/正在同步/);
assert.match(syncStatus({phase:'syncing',uploads:0,downloads:49,transfer:{status:'scanning'}}),/正在扫描变化/);
assert.match(syncStatus({phase:'syncing',uploads:0,downloads:49,transfer:{status:'staging-beta',receivedSize:524288,expectedSize:1048576}}),/0\.5 \/ 1\.0 MB/);
assert.match(syncStatus({phase:'synced',git:{phase:'attention'}}),/文件已同步.*Git 待处理/);
assert.match(syncStatus({phase:'git_operation'}),/Git 操作待完成/);

function element() {
  const classes=new Set(), manual={disabled:false};
  return {value:'',textContent:'',checked:false,disabled:false,open:false,children:[],listeners:{},
    querySelector(selector){assert.equal(selector,'option[value="manual"]');return manual},
    classList:{toggle(name,on){if(on)classes.add(name);else classes.delete(name)},contains(name){return classes.has(name)}},append(...nodes){this.children.push(...nodes)},replaceChildren(...nodes){this.children=nodes},
    addEventListener(name,fn){this.listeners[name]=fn},showModal(){this.open=true},close(){this.open=false}};
}
async function check() {
  const elements=new Map(),calls=[];let failScan=false,nextGitState=null;
  let server={id:'m_'+'a'.repeat(24),revision:'v1',status:'review',bidirectional:true,local_permissions:'posix-user',cloud_version:'initial',captured_at:'2026-11-09T08:00:00Z',git:{ready:false,reason:'No Git in fixture'},unresolved:1,created_at:'2026-11-09T08:00:00Z',files:[
    {path:'doc.md',resolved:false,resolution:'auto'},{path:'code.py',resolved:true,resolution:'cloud'}]};
  const fileVersions=path=>Object.fromEntries(['base','local','cloud','result'].map(side=>[side,{exists:true,binary:false,text:path+' '+side,executable:false,size:20}]));
  const clone=x=>JSON.parse(JSON.stringify(x));
  const state={projectId:'one',current:{sync:null},filesBusy:false,document:{querySelectorAll:()=>[]},window:{confirm:()=>true},
    $:id=>{if(!elements.has(id))elements.set(id,element());return elements.get(id)},node:(tag,cls,text)=>({...element(),textContent:text,className:cls}),
    time:x=>x,toast:()=>{},poll:async()=>{},encodeURIComponent,
    request:async(path,payload)=>{
      calls.push({path,payload});
      if(path==='/api/sync-tasks'){
        const route={prepare:'/api/sync-prepare','git-prepare':'/api/git-prepare',refresh:'/api/changes',apply:'/api/apply',git:'/api/sync-git'}[payload.kind];
        const result=await state.request(route,{id:payload.id,...payload.values});
        return {task:{id:'t_'+ 'a'.repeat(24),status:'complete',stage:'complete',created_at:'2026-11-11T00:00:00Z',result}};
      }
      if(path.startsWith('/api/sync-plan'))return {plan:clone(server)};
      if(path==='/api/sync-prepare'){if(failScan)throw Error('SSH capture 请求超时');server.bidirectional=true;if(nextGitState){server.git=nextGitState;nextGitState=null;server.status='review'}return {plan:clone(server)}}
      if(path==='/api/git-prepare'){if(nextGitState){server.git=nextGitState;nextGitState=null}server.status='review';return {plan:{...clone(server),history_only:true,files:[]}}}
      if(path==='/api/sync-git'){
        if(payload.revision!==server.revision)throw Error('stale Git revision');
        server.revision='v'+(Number(server.revision.slice(1))+1);server.git.exchanged=true;
        if(payload.action==='exchange')return {ok:true,plan:clone(server),output:'History exchanged'};
        server.status='git_changed';
        if(['ff','align'].includes(payload.action))nextGitState={...clone(server.git),relation:'equal',local_ahead:0,cloud_ahead:0};
        if(payload.action==='merge')nextGitState={...clone(server.git),local:{...server.git.local,operation:'MERGE_HEAD',conflicts:['doc.md']}};
        if(payload.action==='abort')nextGitState={...clone(server.git),local:{...server.git.local,operation:null,conflicts:[]}};
        return {ok:payload.action!=='merge',conflicted:payload.action==='merge',plan:clone(server)};
      }
      if(path.startsWith('/api/sync-file')){
        const file=new URL('http://localhost'+path).searchParams.get('path');
        return {plan:clone(server),file:clone(server.files.find(r=>r.path===file)),versions:fileVersions(file),diffs:{local:'-old\n+local',cloud:'-old\n+cloud'}};
      }
      if(path==='/api/sync-resolve'){
        if(payload.revision!==server.revision)throw Error('stale revision');
        server.revision='v'+(Number(server.revision.slice(1))+1);
        const row=server.files.find(r=>r.path===payload.path);row.resolved=true;row.resolution=payload.choice;
        server.unresolved=server.files.filter(r=>!r.resolved).length;
        return {plan:clone(server)};
      }
      throw Error('Unexpected request '+path);
    }};
  vm.createContext(state);vm.runInContext(fs.readFileSync('sync-editor.js','utf8'),state);
  await state.openSyncReview('doc.md');
  assert.equal(elements.get('sync-base').textContent,'doc.md base');
  const original=state.request;
  for(const flag of ['limited','binary']){
    state.request=async(path,payload)=>{
      const reply=await original(path,payload);
      if(reply.versions)Object.assign(reply.versions.result,{[flag]:true,text:null});
      return reply;
    };
    await state.loadSyncFile('doc.md');
    assert.equal(elements.get('sync-result').disabled,true);
    assert.equal(elements.get('sync-executable').disabled,true);
    assert.equal(elements.get('sync-save').disabled,true);
    await elements.get('sync-save').listeners.click();
    assert.equal(calls.some(c=>c.path==='/api/sync-resolve'),false,'Missing preview must never save empty text');
    elements.get('sync-choice').listeners.change({target:{value:'cloud'}});
    assert.equal(elements.get('sync-save').disabled,false);
    await elements.get('sync-save').listeners.click();
    assert.equal(calls.at(-2).payload.choice,'cloud');
    server.revision='v1';server.files[0].resolved=false;server.unresolved=1;
    calls.length=0;
  }
  state.request=original;
  await state.loadSyncFile('doc.md');
  assert.equal(elements.get('sync-apply').disabled,true);
  elements.get('sync-result').value='合并后的中文🙂';elements.get('sync-result').listeners.input();
  await state.loadSyncFile('code.py');
  elements.get('sync-result').value='second draft';elements.get('sync-result').listeners.input();
  await state.loadSyncFile('doc.md');
  assert.equal(elements.get('sync-result').value,'合并后的中文🙂','Changing files must preserve unsaved results');
  await elements.get('sync-save').listeners.click();
  assert.equal(calls.find(c=>c.path==='/api/sync-resolve').payload.text,'合并后的中文🙂');
  assert.equal(elements.get('sync-apply').disabled,true,'Other unsaved files must not silently be skipped');
  await state.loadSyncFile('code.py');
  assert.equal(elements.get('sync-result').value,'second draft');
  await elements.get('sync-save').listeners.click();
  assert.equal(calls.filter(c=>c.path==='/api/sync-resolve')[1].payload.revision,'v2','Own saves advance the other drafts revision');
  assert.equal(elements.get('sync-apply').disabled,false);
  elements.get('sync-result').value='keep on failure';elements.get('sync-result').listeners.input();server.revision='v99';
  await elements.get('sync-save').listeners.click();
  assert.equal(elements.get('sync-result').value,'keep on failure');
  assert.equal(elements.get('sync-message').textContent,'stale revision');
  assert.equal(elements.get('sync-apply').disabled,true);
  assert.equal(calls.some(c=>c.path==='/api/apply'),false,'Saving previews never applies them');
  server.bidirectional=false;
  await state.openSyncReview('code.py');
  assert.equal(calls.some(c=>c.path==='/api/sync-prepare'),false,'Old previews do not discard unsaved editor drafts');
  assert.ok(elements.get('sync-message').textContent.includes('保留'));
  vm.runInContext('syncReview.drafts.clear()',state);
  server.files.push({path:'local-only.md',resolved:true,resolution:'local'});
  await state.openSyncReview('local-only.md');
  assert.ok(calls.some(c=>c.path==='/api/sync-prepare'),'The old cloud-only preview is upgraded when opening a local change');
  assert.equal(elements.get('sync-local').textContent,'local-only.md local');
  vm.runInContext("syncReview={project:'one',plan:null,path:'',detail:null,drafts:new Map(),version:0,busy:false,error:''}",state);
  server.status='applied';failScan=true;
  await assert.rejects(state.openSyncReview(),/请求超时/);
  assert.equal(elements.get('sync-summary').textContent,'同步预览失败，可重新扫描');
  assert.equal(elements.get('sync-rescan').disabled,false,'A failed initial scan can be retried');
  assert.equal(elements.get('sync-close').disabled,false);
  assert.equal(elements.get('sync-save').disabled,true,'Empty previews must not expose stale save controls');
  assert.ok(elements.get('sync-message').textContent.includes('SSH capture 请求超时'));
  server.status='review';failScan=false;
  await elements.get('sync-rescan').listeners.click();
  assert.ok(elements.get('sync-summary').textContent.includes('个文件'));
  assert.equal(elements.get('sync-main').hidden,false);
  server.id='m_'+'b'.repeat(24);server.git={ready:true,exchanged:false,relation:'cloud_ahead',local_ahead:0,cloud_ahead:1,
    local:{available:true,branch:'master',head:'a'.repeat(40),refs:{},dirty:true},cloud:{available:true,branch:'master',head:'b'.repeat(40),refs:{}},
    local_branches:{master:'a'.repeat(40)},cloud_branches:{master:'b'.repeat(40)},cloud_commits:[{oid:'b'.repeat(40),subject:'<script>literal subject</script>',author:'Cloud',date:'now'}]};
  await elements.get('sync-rescan').listeners.click();
  assert.equal(elements.get('sync-include-git').checked,true);
  state.current.cloud_diff={version:'newer',captured_at:'2026-11-11T12:00:00Z'};
  state.renderCloudSnapshot();assert.equal(elements.get('sync-stale').hidden,false,'A newer cloud snapshot marks the preview stale without replacing edits');
  state.current.cloud_diff={};state.renderCloudSnapshot();assert.equal(elements.get('sync-stale').hidden,true);
  assert.ok(elements.get('sync-git-actions').children.some(b=>b.textContent==='本机 master ← 云端 master · 快进'),'Git actions name the source and checked-out destination branch');
  assert.ok(elements.get('sync-git-actions').children.some(b=>b.textContent==='文件已同步：仅对齐本机 master 的提交记录'),'Previously synchronized files have an explicit history-only alignment action');
  elements.get('sync-result').value='retain this unsaved draft';elements.get('sync-result').listeners.input();
  await state.syncGitAction('local','exchange');
  assert.equal(elements.get('sync-result').value,'retain this unsaved draft');
  assert.equal(vm.runInContext('syncReview.drafts.get(syncReview.path).revision',state),server.revision,'History exchange advances draft revisions without losing edits');
  vm.runInContext('syncReview.drafts.clear()',state);server.files=[];server.git.exchanged=false;server.id='m_'+'c'.repeat(24);
  await elements.get('sync-rescan').listeners.click();
  assert.equal(elements.get('sync-apply').disabled,false,'A history-only preview can be applied without changed files');
  assert.ok(elements.get('sync-dialog').classList.contains('sync-history-only'),'History-only previews use the full dialog for Git history');
  await state.syncGitAction('local','ff');
  assert.ok(calls.some(c=>c.path==='/api/sync-git'&&c.payload.action==='ff'&&c.payload.side==='local'));
  assert.equal(vm.runInContext('syncReview.plan.git.relation',state),'equal');
  server.git.relation='diverged';server.git.local_ahead=server.git.cloud_ahead=1;
  await elements.get('sync-rescan').listeners.click();await state.syncGitAction('local','merge');
  assert.ok(elements.get('sync-message').textContent.includes('冲突'));
  assert.ok(elements.get('sync-git-actions').children.some(b=>b.textContent==='中止本机 master 的合并'));
  await state.syncGitAction('local','abort');
  assert.equal(vm.runInContext('syncReview.plan.git.local.operation',state),null);
  const before=calls.length;
  server.git.changed_gitlinks=['sample-data'];server.git.relation='local_ahead';
  await state.openSyncReview('',true);
  assert.ok(elements.get('sync-git-actions').children.some(b=>b.textContent==='按本地已提交版本更新云端子模块并对齐历史'));
  assert.equal(elements.get('sync-title').textContent,'Git 提交与分支');
  assert.equal(elements.get('sync-apply').hidden,true);
  assert.equal(elements.get('sync-git-toggle').hidden,true);
  assert.ok(calls.slice(before).some(c=>c.payload?.kind==='git-prepare'));
  assert.equal(calls.slice(before).some(c=>c.path==='/api/sync-prepare'||c.path.startsWith('/api/sync-file')),false,'Git manager must not scan or download project files');
  await elements.get('sync-rescan').listeners.click();
  await state.syncGitAction('local','merge');
  assert.ok(elements.get('sync-git-actions').children.some(b=>b.textContent==='中止本机 master 的合并'));
  assert.equal(calls.slice(before).some(c=>c.path==='/api/sync-prepare'),false,'Rescanning and resolving Git history stay separate from file synchronization');
  console.log('SYNC_EDITOR_DRAFT_REVISIONS_CHECK_OK');
}
async function checkAutomaticPanel() {
  const dom=new Map(),get=id=>{
    if(!dom.has(id))dom.set(id,Object.assign(element(),{after(){},before(){},closest(){return null},
      dataset:{},attributes:{},selectionEnd:0,clientHeight:230,focus(){this.focused=true},
      setAttribute(name,value){this.attributes[name]=value},
      setSelectionRange(start,end){this.selectionStart=start;this.selectionEnd=end}}));
    return dom.get(id);
  };
  let revision='r1',posted;
  const file={path:'a.txt',resolution:'auto',conflicted:true,local_changed:true,cloud_changed:true};
  const state={projectId:'one',evidence:'files',current:{sync:{id:'p',files:[file]},project_sync:{pending:[file]},config:{},jobs:[]},
    document:{body:element(),createTextNode:text=>text,createElement:element},$:get,
    node:(_tag,_class,text)=>Object.assign(element(),{textContent:text}),poll:async()=>{},toast(){},paintProject(){},
    getComputedStyle:()=>({lineHeight:'22px'}),
    request:async(url,body)=>{
      if(body){posted=body;return {previous_revision:'other-user',revision:'latest'}}
      return {plan:{id:'p',revision},file,versions:Object.fromEntries(['base','local','cloud','result'].map(k=>[k,{text:revision+' '+k,exists:true}]))};
    }};
  vm.createContext(state);
  const run=code=>vm.runInContext(code,state);
  const page=fs.readFileSync('dashboard.html','utf8');
  run(page.slice(page.indexOf("let evidenceStamp="),page.indexOf('\nasync function showValidationLog(')));
  run("let revision='my-draft';"+projectSyncSource);
  run('renderEvidence()');
  const first=get('evidence-body').children;
  run("evidence='tests';renderEvidence()");
  const tests=get('evidence-body').children;
  run("evidence='files';renderEvidence()");
  assert.notEqual(first,tests);
  assert.notEqual(get('evidence-body').children,tests);
  await run("openProjectSyncFile('a.txt')");
  const editor=get('project-sync-result'),feedback=get('project-sync-feedback');
  const conflict='<<<<<<< WORKBENCH_LOCAL\nleft\n||||||| WORKBENCH_BASE\nbase\n=======\nright\n>>>>>>> WORKBENCH_CLOUD';
  editor.value='intro\n'+conflict+'\n'+conflict;
  editor.listeners.input();
  assert.equal(feedback.dataset.state,'error');
  assert.equal(get('project-sync-locate').hidden,false);
  await get('project-sync-confirm').listeners.click();
  assert.equal(posted,undefined,'Unresolved text must not be submitted');
  assert.equal(editor.focused,true);
  assert.equal(editor.selectionStart,editor.value.indexOf('<<<<<<<'));
  get('project-sync-locate').listeners.click();
  assert.equal(editor.selectionStart,editor.value.lastIndexOf('<<<<<<<'));
  get('project-sync-result').value='old draft';
  get('project-sync-result').listeners.input();
  assert.equal(get('project-sync-locate').hidden,true);
  await run("openProjectSyncFile('a.txt')");
  assert.equal(get('project-sync-result').value,'old draft');
  revision='r2';
  await run("openProjectSyncFile('a.txt')");
  assert.equal(get('project-sync-result').value,'r2 result');
  assert.equal(get('project-sync-versions').children.at(-1).children.at(-1).textContent,'old draft');
  await get('project-sync-confirm').listeners.click();
  assert.equal(posted.revision,'r2');assert.equal(posted.text,'r2 result');
  get('cfg-advanced').value='{"name":"my edit"}';
  await run('saveProjectSyncSettings({auto_git:false})');
  assert.equal(run('revision'),'my-draft');
  assert.equal(get('cfg-advanced').value,'{"name":"my edit"}');
}
Promise.all([check(),checkAutomaticPanel()]).catch(error=>{console.error(error);process.exitCode=1});

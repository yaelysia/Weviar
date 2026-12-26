'use strict';
// Drafts stay in this editor when output pushes or the file selection changes.
let syncReview={project:'',plan:null,path:'',detail:null,drafts:new Map(),version:0,busy:false,error:''};
const projectDrafts=new Map();
const syncStages={queued:'已排队',waiting:'等待同步操作',capturing:'固定云端快照',transferring:'传输变化文件',releasing:'释放云端快照',git_history:'核对 Git 历史',comparing:'比较两端文件',publishing:'保存预览',preparing:'准备写回',cloud_pending:'核对并写回云端',cloud_applied:'云端写回已确认',local_pending:'核对并写回本地',local_applied:'处理本地权限',permissions_applied:'校验共同基线',baseline_pending:'发布共同基线',complete:'已完成',cancelled:'已取消'};
function syncTaskText(task){return (task.status==='error'?'失败 · ':'')+(task.status==='retry_wait'?'连接中断，等待自动恢复':task.status==='cancelling'?'正在取消，等待当前步骤结束':task.stage==='updating_data'?'正在传输数据对象（可取消并复用完整缓存）':task.stage==='publishing_data'?'正在更新数据版本并核对提交记录':syncStages[task.stage]||task.stage)+(task.files!==undefined?' · '+task.files+' 个文件':'')}
async function runSyncTask(kind,values={},id=syncReview.project,onProgress=null,existing=null){
 let task=existing||(await request('/api/sync-tasks',{id,kind,values})).task;
 for(;;){
  if(onProgress)onProgress(task);
  if(task.status==='complete')return task.result||(await request('/api/sync-tasks?id='+encodeURIComponent(id)+'&task='+task.id)).task.result;
  if(['error','cancelled'].includes(task.status)){const error=new Error(task.error||'同步任务未完成');error.task=task;throw error}
  await new Promise(resolve=>setTimeout(resolve,750));
  task=(await request('/api/sync-tasks?id='+encodeURIComponent(id)+'&task='+task.id)).task;
 }
}
function syncProgress(task){
 syncReview.task=task;renderSyncPlan();syncMessage(syncTaskText(task));
}
function renderSyncProgress(){
 const task=syncReview.task||((current?.sync_task?.project_id===syncReview.project)?current.sync_task:null);
 const active=task&&['queued','working','cancelling','retry_wait'].includes(task.status);
 $('sync-task-progress').hidden=!task;
 $('sync-cancel').hidden=!active||!task.cancellable;
 $('sync-cancel').disabled=task?.status==='cancelling';
 $('sync-cancel').textContent=task?.stage==='updating_data'?'取消传输（保留续传缓存）':'取消扫描';
 if(task){$('sync-task-stage').textContent=syncTaskText(task);const seconds=Math.max(0,Math.floor(((task.finished_at?Date.parse(task.finished_at):Date.now())-Date.parse(task.started_at||task.created_at))/1000));const timings=(task.timings||[]).filter(row=>row.seconds>=.1).map(row=>(syncStages[row.stage]||row.stage)+' '+row.seconds.toFixed(1)+' 秒');$('sync-task-elapsed').textContent='已用 '+seconds+' 秒'+(timings.length?' · '+timings.join(' · '):'')}
}
function renderSyncEntry(){
 const task=current?.sync_task;
 if(syncReview.project===projectId&&task?.id===syncReview.task?.id){syncReview.task=task;renderSyncProgress()}
 renderCloudSnapshot();
}
function renderCloudSnapshot(){
 const d=current?.cloud_diff||{};
 const plan=syncReview.plan;
 const newer=plan?.status==='review'&&d.version&&plan.cloud_version&&d.version!==plan.cloud_version&&Date.parse(d.captured_at)>=Date.parse(plan.captured_at);
 $('sync-stale').hidden=!newer;
 if(newer)$('sync-stale').textContent='预览生成后云端已有新内容。请重新扫描查看最新差异；当前编辑草稿仍保留。';
}
function syncMessage(text,error=false){$('sync-message').textContent=text;$('sync-message').classList.toggle('error',error)}
function syncLabel(row){return !row.resolved?'待解决冲突':({auto:'已自动合并',permissions:'仅执行权限不同',manual:'已编辑合并',local:'保留本机',delete:'删除文件',same:'两端一致',cloud:'使用云端'})[row.resolution]||'可同步'}
function renderSyncGit(){
 const {plan,busy,drafts}=syncReview,g=plan?.git;
 $('sync-git-panel').hidden=!plan;$('sync-git-toggle').hidden=!!syncReview.historyOnly||!g?.ready;
 if(!plan)return false;
 if(syncReview.gitPlanId!==plan.id){syncReview.gitPlanId=plan.id;syncReview.includeGit=plan.operation?.include_git??(!!g?.ready&&!!g.local?.available&&!!g.cloud?.available)}
 $('sync-include-git').checked=!!syncReview.includeGit;$('sync-include-git').disabled=busy||plan.status!=='review'||!!(plan.operation&&plan.operation.stage!=='complete');
 const actions=$('sync-git-actions');actions.replaceChildren();
 $('sync-git-details').hidden=!g?.ready;
 if(!g?.ready){$('sync-git-summary').textContent=g?.error?'Git 预览失败':'尚无可交换的 Git 历史';$('sync-git-status').textContent=g?.error||g?.reason||'旧预览尚未包含 Git 历史，请重新扫描。';return false}
 const relations={equal:'当前提交一致',local_ahead:'本机领先',cloud_ahead:'云端领先',diverged:'两端已分叉',unrelated:'两端无共同祖先',local_only:'仅本机有提交',cloud_only:'仅云端有提交',empty:'暂无提交'};
 $('sync-git-summary').textContent=(relations[g.relation]||'')+' · 本机独有 '+g.local_ahead+' · 云端独有 '+g.cloud_ahead+' · '+(g.exchanged?'历史已交换':'历史待交换');
 const notes=[];
 for(const side of ['local','cloud']){
  const s=g[side],label=side==='local'?'本机':'云端';
  notes.push(label+'：'+(s.available?(s.branch||'分离 HEAD')+' · '+(s.head?.slice(0,10)||'尚无提交')+(s.staged?' · 有暂存改动':s.dirty?' · 有未提交改动':' · 工作区干净'):'尚未初始化 Git'));
  if(s.operation)notes.push(label+'正在进行 '+(s.operation==='MERGE_HEAD'?'Git 合并':s.operation)+(s.conflicts?.length?'，未解决冲突 '+s.conflicts.length+' 个：'+s.conflicts.slice(0,8).join('、'):''));
  const branches=$('sync-git-'+side+'-branches');branches.replaceChildren();
  for(const [name,oid] of Object.entries(g[side+'_branches']||{}))branches.append(node('div','sync-git-branch',name+' · '+oid.slice(0,10)));
  const tags=Object.keys(s.refs||{}).filter(k=>k.startsWith('refs/tags/'));branches.append(node('span','hint','标签 '+tags.length+' 个'));
  const log=$('sync-git-'+side+'-log');log.replaceChildren();
  for(const commit of g[side+'_commits']||[]){const item=node('li','',commit.subject);item.title=commit.oid;item.append(node('span','sync-git-commit-meta',commit.oid.slice(0,10)+' · '+commit.author+' · '+time(commit.date,true)));log.append(item)}
 }
 if(g.tag_conflicts?.length)notes.push('同名标签指向不同对象：'+g.tag_conflicts.join('、')+'。历史交换保留双方版本，现有同名标签保持原值。');
 if((g.relation==='cloud_ahead'&&g.local.dirty)||(g.relation==='local_ahead'&&g.cloud.dirty))notes.push('若此前已经同步过文件，请使用“文件已同步：仅对齐提交记录”。核对内容后衔接历史与暂存区，保留工作文件；同步遗留的旧暂存会消解，独立暂存会保留。');
 $('sync-git-status').textContent=notes.join('\n');
 function button(label,side,action,unrelated=false){
  const b=node('button','button small',label);b.type='button';b.disabled=busy||plan.status!=='review'||(action!=='exchange'&&drafts.size>0);
  b.addEventListener('click',()=>syncGitAction(side,action,unrelated));actions.append(b);
 }
 button(g.exchanged?'再次核对并交换历史':!g.local.available||!g.cloud.available?'初始化并交换历史':'只交换 Git 历史','local','exchange');
 if(g.changed_gitlinks?.length&&g.relation==='local_ahead'){
  notes.push('待更新的数据子模块：'+g.changed_gitlinks.join('、')+'。普通文件同步不传输这些数据，请选择下方子模块更新。');
  $('sync-git-status').textContent=notes.join('\n');
  button('按本地已提交版本更新云端子模块并对齐历史','cloud','gitlinks');
  button('通过代理更新子模块（消耗代理流量）','cloud','gitlinks-proxy');
 }
 for(const side of ['local','cloud']){
  const s=g[side],label=side==='local'?'本机':'云端';
  const other=side==='local'?'cloud':'local',branch=label+' '+(s.branch||(s.available?'分离 HEAD':'初始化后的当前分支')),source=(side==='local'?'云端':'本机')+' '+(g[other].branch||'分离 HEAD');
  if(s.operation==='MERGE_HEAD'){
   if(!s.conflicts?.length)button('完成'+branch+' 的合并提交',side,'continue');
   button('中止'+branch+' 的合并',side,'abort');continue;
  }
  if(s.operation)continue;
  if((side==='local'&&['cloud_ahead','cloud_only'].includes(g.relation))||(side==='cloud'&&['local_ahead','local_only'].includes(g.relation))){
   button(branch+' ← '+source+' · 快进',side,'ff');
   if(s.head&&s.dirty)button('文件已同步：仅对齐'+branch+' 的提交记录',side,'align');
  }
  if(['diverged','unrelated'].includes(g.relation))button(branch+' ← '+source+' · '+(g.relation==='unrelated'?'合并独立历史':'合并'),side,'merge',g.relation==='unrelated');
 }
 return !!syncReview.includeGit&&!g.exchanged;
}
function renderSyncPlan(){
 const {plan,drafts,busy}=syncReview;
 $('sync-dialog').classList.toggle('sync-history-only',!!plan&&!plan.files.length);
 $('sync-title').textContent=syncReview.historyOnly?'Git 提交与分支':'同步预览与合并';
 $('sync-apply').hidden=!!syncReview.historyOnly;
 const list=$('sync-files'),scroll=list.scrollTop;list.replaceChildren();
 const gitPending=renderSyncGit();
 renderSyncProgress();$('sync-rescan').disabled=busy;$('sync-close').disabled=false;
 renderCloudSnapshot();
 if(!plan){
  $('sync-summary').textContent=syncReview.error?'同步预览失败，可重新扫描':busy?'正在获取云端差异并生成预览…':'尚未生成同步预览';
  $('sync-main').hidden=true;
  for(const id of ['sync-apply','sync-save','sync-choice','sync-executable'])$(id).disabled=true;
  $('sync-result').readOnly=true;return;
 }
 $('sync-summary').textContent=syncReview.historyOnly?'只查询 Git 历史，不下载项目文件 · 核对于 '+time(plan.created_at,true):plan.files.length+' 个文件 · '+plan.unresolved+' 个待解决冲突 · '+(plan.bidirectional?'包含本地与云端变化 · ':'')+'扫描于 '+time(plan.created_at,true);
 for(const row of plan.files){
  const button=node('button','sync-file-button'+(row.path===syncReview.path?' active':''));button.type='button';button.disabled=busy;
  button.append(node('span','sync-file-path',row.path),node('span','tag '+(!row.resolved?'red':row.resolution==='auto'?'green':''),drafts.has(row.path)?'尚未保存':syncLabel(row)));
  button.addEventListener('click',()=>loadSyncFile(row.path).catch(e=>syncMessage(e.message,true)));$('sync-files').append(button);
 }
 list.scrollTop=scroll;
 $('sync-apply').textContent=plan.status==='applied'?'同步已完成':plan.operation&&plan.operation.stage!=='complete'?'继续未完成同步':!plan.files.length?(gitPending?'交换 Git 历史':plan.git?.exchanged?'历史已交换':'暂无文件改动'):'同步 '+plan.files.length+' 个文件到两端工作区'+(syncReview.includeGit?'并交换历史':'');
 $('sync-apply').disabled=busy||plan.status!=='review'||(!plan.files.length&&!gitPending)||plan.unresolved>0||drafts.size>0;
 $('sync-save').disabled=busy||!syncReview.detail||plan.status!=='review'||(!drafts.has(syncReview.path)&&syncReview.detail.file.resolved);
 $('sync-choice').disabled=busy||!syncReview.detail||plan.status!=='review';
 $('sync-result').readOnly=busy||!syncReview.detail||plan.status!=='review';
 const noEdit=!syncReview.detail||syncReadOnly(syncReview.detail.versions);
 $('sync-executable').disabled=busy||noEdit||plan.status!=='review'||$('sync-choice').value==='delete';
 if(noEdit&&!drafts.has(syncReview.path))$('sync-save').disabled=true;
 if(!plan.files.length){$('sync-main').hidden=true;list.append(node('p','hint',syncReview.historyOnly?'文件仍由自动同步处理，这里只管理 Git 提交。':'文件内容一致，可单独处理 Git 历史。'))}else $('sync-main').hidden=false;
}
function renderSyncDiff(id,text){
 const box=$(id);box.replaceChildren();
 if(!text){box.textContent='内容与共同基线相同。';return}
 for(const line of text.split('\n'))box.append(node('span',line.startsWith('+')?'diff-add':line.startsWith('-')?'diff-remove':line.startsWith('@@')?'diff-hunk':'',line));
}
function syncReadOnly(versions){return Object.values(versions).some(file=>file.limited||file.binary)}
function syncFileText(version){return !version.exists?'（文件不存在）':version.limited?'（超过 512 KiB，省略预览，请选择保留的版本）':version.binary?'（二进制内容，无法按文本编辑）':version.text}
function showSyncDraft(draft){
 $('sync-choice').value=draft.choice;if($('sync-result').value!==draft.text)$('sync-result').value=draft.text;$('sync-result').disabled=draft.binary||draft.choice==='delete'||syncReview.plan.status!=='review';
 $('sync-executable').checked=draft.executable;$('sync-executable').disabled=draft.binary||draft.choice==='delete'||syncReview.plan.status!=='review';
 $('sync-save-status').textContent=syncReview.drafts.has(syncReview.path)?'尚未保存；保存只更新预览，应用后才写入两端工作区，不自动提交。':!syncReview.detail?.file.resolved?'此文件仍有冲突，请编辑或选择版本后保存。':'预览已保存；应用时核对双端版本，写入两端当前工作区，不自动提交或切换分支。';
}
async function loadSyncFile(path){
 if(syncReview.busy)return;
 const version=++syncReview.version;syncReview.path=path;syncReview.detail=null;renderSyncPlan();$('sync-file-status').textContent='正在读取文件内容…';
 const value=await request('/api/sync-file?diff=1&id='+encodeURIComponent(syncReview.project)+'&plan='+encodeURIComponent(syncReview.plan.id)+'&path='+encodeURIComponent(path));
 if(version!==syncReview.version)return;
 syncReview.plan=value.plan;syncReview.detail=value;$('sync-path').textContent=path;$('sync-file-status').textContent=syncLabel(value.file);
 for(const side of ['base','local','cloud']){
  const file=value.versions[side];$('sync-'+side).textContent=syncFileText(file);
  $('sync-'+side+'-meta').textContent=file.exists?file.size.toLocaleString()+' 字节'+(file.executable?' · 可执行':''):'文件不存在';
 }
 renderSyncDiff('sync-local-diff',value.diffs.local);renderSyncDiff('sync-cloud-diff',value.diffs.cloud);
 const limited=syncReadOnly(value.versions);
 $('sync-choice').querySelector('option[value="manual"]').disabled=limited;
 const result=value.versions.result,draft=syncReview.drafts.get(path)||{choice:limited?'':result.exists?'manual':'delete',
   text:result.text||'',binary:limited||result.binary,executable:result.executable,revision:value.plan.revision};
 showSyncDraft({...draft,binary:limited||draft.binary});renderSyncPlan();
 if(limited&&!syncReview.drafts.has(path))syncMessage('无法预览完整内容，请选择要保留的版本或删除文件。');
}
function editSyncDraft(choice){
 if(!syncReview.detail||syncReview.busy)return;
 const value=syncReview.detail,existing=syncReview.drafts.get(syncReview.path);
 if(choice==='manual'&&syncReadOnly(value.versions))return;
 const draft={choice,text:$('sync-result').value,binary:false,executable:$('sync-executable').checked,revision:existing?.revision||value.plan.revision};
 if(choice==='local'||choice==='cloud'){
  const file=value.versions[choice];draft.text=file.text||'';draft.binary=syncReadOnly(value.versions);draft.executable=file.executable;
 }else if(choice==='delete'){draft.text='';draft.executable=false}
 // Typing into a chosen text version makes it an explicit edited result.
 syncReview.drafts.set(syncReview.path,draft);showSyncDraft(draft);renderSyncPlan();
}
async function openSyncReview(path='',historyOnly=false){
 if(syncReview.busy&&syncReview.project===projectId){if(!$('sync-dialog').open)$('sync-dialog').showModal();return}
 if(syncReview.busy||!projectId)return;
 const id=projectId;
 try{
  if(syncReview.project!==id){
   if(syncReview.drafts.size)projectDrafts.set(syncReview.project,{drafts:syncReview.drafts,plan:syncReview.plan});
   else projectDrafts.delete(syncReview.project);
   syncReview={project:id,plan:null,path:'',detail:null,drafts:new Map(),...projectDrafts.get(id),version:syncReview.version+1,busy:false,error:''};
  }
  if(!!syncReview.historyOnly!==historyOnly&&syncReview.drafts.size){if(!$('sync-dialog').open)$('sync-dialog').showModal();syncMessage('请先保存当前文件合并草稿；草稿保留后再打开 Git 提交。',true);return}
  syncReview.historyOnly=historyOnly;
  syncReview.busy=true;syncReview.error='';renderSyncPlan();
  if(!$('sync-dialog').open)$('sync-dialog').showModal();syncMessage('正在读取同步预览…');
  const active=current?.sync_task;
  if((!historyOnly||active?.kind==='git')&&active&&['queued','working','cancelling','retry_wait'].includes(active.status)){
   const result=await runSyncTask(active.kind,{},id,syncProgress,active);
   if(result.plan)syncReview.plan=result.plan;
  }
  const {plan}=historyOnly?await runSyncTask('git-prepare',{},id,syncProgress):await request('/api/sync-plan?id='+encodeURIComponent(id));
  const needsScan=plan?.status!=='review'||!plan.bidirectional||!plan.local_permissions||!plan.cloud_version||!('git' in plan)||(path&&!plan.files.some(r=>r.path===path));
  if(historyOnly||!needsScan||syncReview.drafts.size)syncReview.plan=plan||syncReview.plan;
  else{syncReview.plan=null;syncReview.detail=null;renderSyncPlan();syncReview.plan=(await runSyncTask('prepare',{},id,syncProgress)).plan;syncReview.drafts.clear()}
  syncReview.busy=false;renderSyncPlan();syncMessage(syncReview.plan.error||(historyOnly?'本次只核对提交，文件仍自动同步。选择按钮指定合入哪一端的当前分支。':syncReview.plan.files.length?'文件同步写入两端当前工作区，不自动提交；Git 分支操作使用上方独立按钮。':'没有待同步文件；可在上方交换历史或操作指定 Git 分支。'),!!syncReview.plan.error);
  if(!historyOnly&&needsScan&&syncReview.drafts.size)syncMessage('已保留尚未保存的合并草稿。请先保存，再点击“重新扫描”纳入本地新改动。');
  if(syncReview.plan.files.length)await loadSyncFile(syncReview.plan.files.some(r=>r.path===path)?path:syncReview.plan.files.find(r=>!r.resolved)?.path||syncReview.plan.files[0].path);
 }catch(e){syncReview.error=e.message;syncMessage('同步预览失败：'+e.message,true);throw e}finally{syncReview.busy=false;renderSyncPlan()}
}
$('sync-include-git').addEventListener('change',()=>{syncReview.includeGit=$('sync-include-git').checked;renderSyncPlan()});
$('sync-close').addEventListener('click',()=>$('sync-dialog').close());
$('sync-cancel').addEventListener('click',async()=>{if(!syncReview.task?.cancellable)return;try{syncProgress((await request('/api/sync-task-cancel',{id:syncReview.project,task:syncReview.task.id})).task)}catch(e){syncMessage(e.message,true)}});
$('sync-result').addEventListener('input',()=>editSyncDraft('manual'));
$('sync-executable').addEventListener('change',()=>editSyncDraft('manual'));
$('sync-choice').addEventListener('change',e=>editSyncDraft(e.target.value));
document.querySelectorAll('[data-sync-view]').forEach(button=>button.addEventListener('click',()=>{
 const versions=button.dataset.syncView==='versions';$('sync-versions').hidden=!versions;$('sync-diffs').hidden=versions;
 document.querySelectorAll('[data-sync-view]').forEach(b=>b.classList.toggle('active',b===button));
}));
$('sync-save').addEventListener('click',async()=>{
 if(!syncReview.detail||syncReview.busy)return;
 const {file,versions,plan}=syncReview.detail,path=syncReview.path;
 const draft=syncReview.drafts.get(path)||{choice:versions.result.exists?'manual':'delete',text:$('sync-result').value,executable:$('sync-executable').checked,revision:plan.revision};
 if(syncReadOnly(versions)&&(!syncReview.drafts.has(path)||draft.choice==='manual')){syncMessage('请选择保留本机或云端的完整版本，或删除文件。',true);return}
 syncReview.busy=true;renderSyncPlan();
 try{
  const value=await request('/api/sync-resolve',{id:syncReview.project,plan:syncReview.plan.id,revision:draft.revision,path,choice:draft.choice,text:draft.text,executable:draft.executable});
  const previousRevision=draft.revision;
  for(const d of syncReview.drafts.values())if(d.revision===previousRevision)d.revision=value.plan.revision;
  syncReview.drafts.delete(path);syncReview.plan=value.plan;syncMessage('已保存此文件的合并结果，尚未写入项目。');
  syncReview.busy=false;await loadSyncFile(path);
 }catch(e){syncMessage(e.message,true)}finally{syncReview.busy=false;renderSyncPlan()}
});
$('sync-rescan').addEventListener('click',async()=>{
 if(syncReview.busy)return;
 if(syncReview.drafts.size&&!window.confirm('重新扫描会丢弃尚未保存的编辑，是否继续？'))return;
 syncReview.busy=true;syncReview.error='';renderSyncPlan();syncMessage('正在重新读取两端版本；输入未变化的已保存合并结果会保留…');
 try{
  const {plan}=await runSyncTask(syncReview.historyOnly?'git-prepare':'prepare',{},syncReview.project,syncProgress);syncReview.plan=plan;syncReview.drafts.clear();syncReview.detail=null;
  syncReview.busy=false;renderSyncPlan();syncMessage('已刷新预览，尚未修改两端项目。');
  if(plan.files.length)await loadSyncFile(plan.files.find(r=>!r.resolved)?.path||plan.files[0].path);
 }catch(e){syncReview.error=e.message;syncMessage('同步预览失败：'+e.message,true)}finally{syncReview.busy=false;renderSyncPlan()}
});
$('sync-apply').addEventListener('click',async()=>{
 if(syncReview.busy||syncReview.drafts.size||syncReview.plan.unresolved)return;
 syncReview.busy=true;renderSyncPlan();syncMessage('正在检查两端版本并应用合并…');
 try{
  const value=await runSyncTask('apply',{plan:syncReview.plan.id,revision:syncReview.plan.revision,include_git:!!syncReview.includeGit},syncReview.project,syncProgress);
  const summary='已同步 '+value.plan.files.length+' 个文件'+(syncReview.includeGit&&value.plan.git?.exchanged?'，Git 历史已交换':'');
  syncReview.plan=value.plan;syncMessage(summary+'。正在检查后续云端改动…');
  try{const latest=await runSyncTask('refresh',{},syncReview.project,syncProgress);syncMessage(summary+'；后续云端改动 '+latest.files.length+' 个。')}
  catch(e){syncMessage('同步已完成；刷新后续改动失败：'+e.message,true)}
  await poll();
 }catch(e){
  syncMessage(e.message,true);
  try{const latest=await request('/api/sync-plan?id='+encodeURIComponent(syncReview.project));if(latest.plan?.id===syncReview.plan.id)syncReview.plan=latest.plan}catch(ignored){}
 }finally{syncReview.busy=false;renderSyncPlan();if(syncReview.detail)showSyncDraft({choice:$('sync-choice').value,text:$('sync-result').value,binary:syncReadOnly(syncReview.detail.versions),executable:$('sync-executable').checked})}
});

async function syncGitAction(side,action,allow_unrelated=false){
 if(syncReview.busy||!syncReview.plan)return;
 if(action!=='exchange'&&syncReview.drafts.size){syncMessage('请先保存当前文件合并草稿，再执行 Git 分支操作。',true);return}
 if(action==='abort'&&!window.confirm('将按 Git 原生规则中止'+(side==='local'?'本机':'云端')+'正在进行的合并。合并期间的工作区改动可能被撤销，是否继续？'))return;
 const previous=syncReview.plan.revision,path=syncReview.path;
 syncReview.busy=true;renderSyncPlan();syncMessage(action.startsWith('gitlinks')?'正在通过 SSH 更新云端数据子模块，再核对并对齐提交；可关闭窗口，任务继续运行…':action==='exchange'?'正在交换 Git 提交、分支和标签…':action==='align'?'正在核对文件与来源历史，衔接同步遗留暂存并保留独立修改…':'正在执行原生 Git 操作…');
 try{
  const result=await runSyncTask('git',{plan:syncReview.plan.id,revision:previous,side,action,allow_unrelated},syncReview.project,syncProgress);
  syncReview.plan=result.plan;
  if(action==='exchange'){
   for(const draft of syncReview.drafts.values())if(draft.revision===previous)draft.revision=result.plan.revision;
   if(syncReview.detail)syncReview.detail.plan=result.plan;
   syncMessage(result.output);return;
  }
  const overwritten=/local changes[\s\S]*overwritten|untracked working tree files[\s\S]*overwritten/i.test(result.error||'');
  const message=result.ok?(action==='align'?result.output:'Git 操作已完成。'):result.conflicted?'Git 合并产生冲突，已保留原生合并状态；可在项目对话中解决并暂存，或选择中止合并。':overwritten?'Git 保留了本地未提交改动，未执行快进。若文件已通过同步到位，请使用“文件已同步：仅对齐提交记录”；否则先处理未提交改动。':'Git 操作未完成：'+(result.error||result.output||'请检查当前 Git 状态');
  syncMessage('正在重新扫描文件和历史… '+message,!result.ok);
  try{
   syncReview.plan=(await runSyncTask(syncReview.historyOnly?'git-prepare':'prepare',{},syncReview.project,syncProgress)).plan;syncReview.detail=null;
   syncReview.busy=false;renderSyncPlan();
   if(syncReview.plan.files.length)await loadSyncFile(syncReview.plan.files.some(r=>r.path===path)?path:syncReview.plan.files[0].path);
   syncMessage(message,!result.ok);
  }catch(error){syncMessage(message+' 重新扫描失败：'+error.message,true)}
 }catch(error){
  if(action!=='exchange')syncReview.plan={...syncReview.plan,status:'git_changed'};
  syncMessage('Git 历史操作失败：'+error.message+'；已导入的历史保留，可重新扫描核对。',true);
 }
 finally{syncReview.busy=false;renderSyncPlan()}
}

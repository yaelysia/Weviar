'use strict';
// One project state, independent of the selected native session.
let projectSyncTab='pending',projectSyncDetail=null;
const projectSyncDrafts=new Map();
let projectSyncRequest=0;
async function saveProjectSyncSettings(values){
 const id=projectId;
 const value=await request('/api/project-sync',{id,action:'settings',...values});
 if(projectId!==id)return;
 if(revision!==value.previous_revision){await poll();return}
 revision=value.revision;
 try{const draft=JSON.parse($('cfg-advanced').value);Object.assign(draft,values);$('cfg-advanced').value=JSON.stringify(draft,null,2)}catch(_){}
 await poll();
}
const projectSyncLabels={synced:'文件已同步',waiting_idle:'正在重新核对同步状态',waiting_publish:'等待当前文件写回完成',syncing:'正在同步',
 conflict:'文件需要确认',git_operation:'Git 操作待完成，文件同步暂停',disconnected:'连接已断开，恢复后继续',connecting:'正在连接同步服务',retrying:'正在重新核对文件',paused:'自动同步已暂停'};
function projectSyncText(value){
 if(!value)return '正在连接同步服务';
 if(value.phase==='synced'&&value.git?.phase==='attention')return '文件已同步 · Git 待处理';
 if(value.phase==='conflict')return (value.conflicts||0)+' 个文件需要确认';
 if(value.phase==='syncing'){
  const progress=value.transfer;
  if(progress?.status==='watching')return '等待传输启动 · '+(progress.waiting_seconds||0)+' 秒 · 停滞时自动重试';
  const amount=progress?.expectedSize?' · '+(Number(progress.receivedSize||0)/1048576).toFixed(1)+' / '+(Number(progress.expectedSize)/1048576).toFixed(1)+' MB':'';
  const stage=progress?.status==='scanning'?'正在扫描变化':progress?.status==='transitioning'?'正在写入传输缓存':'正在同步';
  return stage+' · 上传 '+(value.uploads||0)+' 项，下载 '+(value.downloads||0)+' 项'+amount;
 }
 return projectSyncLabels[value.phase]||'正在核对两端文件';
}
const projectSyncEntry=node('button','button project-sync-entry');projectSyncEntry.id='project-sync-entry';projectSyncEntry.type='button';
$('desktop-files').before(projectSyncEntry);
projectSyncEntry.addEventListener('click',()=>showDesktopEvidence('files'));
const syncBeforeLabel=node('label','project-sync-send');
const syncBeforeInput=document.createElement('input');syncBeforeInput.type='checkbox';syncBeforeInput.id='sync-before-send';
const syncBeforeText=node('span','','同步本地修改后发送');
syncBeforeLabel.append(syncBeforeInput,syncBeforeText);
syncBeforeLabel.title='先完成当前本地修改的同步，再自动发送这条消息；不等待其他 Claude 会话结束。未勾选时直接按引导或排队方式发送。';
$('message-mode-hint').after(syncBeforeLabel);
const syncDialog=document.createElement('dialog');syncDialog.id='project-sync-dialog';syncDialog.className='project-sync-dialog';
syncDialog.innerHTML='<header><div><strong>确认文件版本</strong><p class="hint" id="project-sync-path"></p></div><button type="button" class="button" id="project-sync-close">关闭</button></header><div class="project-sync-scroll"><p class="hint" id="project-sync-explanation"></p><div class="project-sync-versions" id="project-sync-versions"></div><div class="project-sync-choice"><label>同步内容 <select class="select" id="project-sync-choice"><option value="manual">编辑合并结果</option><option value="local">保留本地版本</option><option value="cloud">保留云端版本</option><option value="delete">删除两端文件</option></select></label><button type="button" class="button small" id="project-sync-locate" hidden>定位冲突</button></div><textarea id="project-sync-result" spellcheck="false" wrap="off" aria-label="合并结果" aria-describedby="project-sync-feedback"></textarea><label class="hint"><input type="checkbox" id="project-sync-executable"> 用户可执行</label></div><footer><span class="hint" id="project-sync-feedback" role="status"></span><button type="button" class="button" id="project-sync-confirm">确认并同步</button></footer>';
document.body.append(syncDialog);
$('project-sync-close').onclick=()=>syncDialog.close();
function syncDetailKey(){return projectSyncDetail?projectSyncDetail.project+':'+projectSyncDetail.file.path:''}
function rememberSyncDraft(){if(projectSyncDetail)projectSyncDrafts.set(syncDetailKey(),{revision:projectSyncDetail.plan.revision,plan:projectSyncDetail.plan.id,choice:$('project-sync-choice').value,text:$('project-sync-result').value,executable:$('project-sync-executable').checked})}
function projectSyncMarkers(text){
 return Array.from(text.matchAll(/^(<<<<<<< WORKBENCH_LOCAL|\|\|\|\|\|\|\| WORKBENCH_BASE|>>>>>>> WORKBENCH_CLOUD)\r?$/gm));
}
function projectSyncFeedback(message,error=false){
 const feedback=$('project-sync-feedback');feedback.textContent=message;feedback.dataset.state=error?'error':'';
}
function updateProjectSyncFeedback(){
 const structural=projectSyncDetail?.file.resolution==='structure';
 const editor=$('project-sync-result');
 const blocked=!structural&&$('project-sync-choice').value==='manual'&&projectSyncMarkers(editor.value).length>0;
 $('project-sync-locate').hidden=!blocked;
 editor.setAttribute('aria-invalid',String(blocked));
 if(structural)projectSyncFeedback('文件与目录结构冲突。请在工作区整理此路径及其子项，随后会自动重新扫描。',true);
 else if(!$('project-sync-choice').value)projectSyncFeedback('无法预览完整内容，请选择要保留的版本或删除文件。',true);
 else if(blocked)projectSyncFeedback('合并稿还有冲突。请定位并处理冲突，或选择保留本地或云端版本。',true);
 else projectSyncFeedback('确认后将自动排入同步。');
}
function locateProjectSyncConflict(next=false){
 const editor=$('project-sync-result'),marks=projectSyncMarkers(editor.value);
 const openings=marks.filter(mark=>mark[0].startsWith('<<<<<<<'));
 const locations=openings.length?openings:marks;
 const mark=(next&&locations.find(item=>item.index>=editor.selectionEnd))||locations[0];
 if(!mark)return;
 editor.focus();
 editor.setSelectionRange(mark.index,mark.index+mark[0].length);
 const row=editor.value.slice(0,mark.index).split('\n').length-1;
 const lineHeight=parseFloat(getComputedStyle(editor).lineHeight);
 editor.scrollTop=Math.max(0,row*lineHeight-editor.clientHeight/3);
 editor.scrollLeft=0;
}
$('project-sync-locate').addEventListener('click',()=>locateProjectSyncConflict(true));
$('project-sync-result').addEventListener('input',()=>{$('project-sync-choice').value='manual';rememberSyncDraft();updateProjectSyncFeedback()});
$('project-sync-executable').addEventListener('change',rememberSyncDraft);
$('project-sync-choice').addEventListener('change',()=>{
 const choice=$('project-sync-choice').value,versions=projectSyncDetail?.versions;
 if(versions&&['local','cloud'].includes(choice)){$('project-sync-result').value=versions[choice].text||'';$('project-sync-executable').checked=versions[choice].executable}
 if(choice==='delete')$('project-sync-result').value='';rememberSyncDraft();updateProjectSyncFeedback();
});
async function openProjectSyncFile(path){
 const id=projectId,plan=current?.sync,requestId=++projectSyncRequest;
 if(!plan||!plan.files.some(row=>row.path===path)){toast('文件正在重新核对，请稍候');return}
 const value=await request('/api/sync-file?id='+encodeURIComponent(id)+'&plan='+plan.id+'&path='+encodeURIComponent(path));
 if(projectId!==id||requestId!==projectSyncRequest)return;projectSyncDetail={...value,project:id};
 $('project-sync-path').textContent=path;
 $('project-sync-explanation').textContent=value.file.conflicted?'两端都修改了这个文件，自动合并无法确定结果。选择要保留的版本，或直接编辑合并结果。其他文件会继续自动同步。':'查看已准备的同步内容；文件自动同步，不等待会话结束。';
 const box=$('project-sync-versions');box.replaceChildren();
 for(const [side,title] of [['base','共同版本'],['local','本地'],['cloud','云端']]){
  const section=node('section'),heading=node('strong','',title),content=node('pre','',value.versions[side].exists?(value.versions[side].limited?'超过 512 KiB，省略预览 · '+value.versions[side].size+' 字节':value.versions[side].binary?'二进制文件 · '+value.versions[side].size+' 字节':value.versions[side].text||''):'文件不存在');
  section.append(heading,content);box.append(section);
 }
 const previous=projectSyncDrafts.get(syncDetailKey());
 const saved=previous?.plan===value.plan.id&&previous.revision===value.plan.revision?previous:null;
 if(previous&&!saved){
  const old=node('details'),summary=node('summary','','上次编辑的草稿（文件版本已更新）');
  old.append(summary,node('pre','',previous.text));box.append(old);
 }
 const limited=Object.values(value.versions).some(file=>file.limited||file.binary);
 $('project-sync-choice').querySelector('option[value="manual"]').disabled=limited;
 $('project-sync-result').disabled=limited;
 $('project-sync-executable').disabled=limited;
 $('project-sync-choice').value=limited?(saved&&saved.choice!=='manual'?saved.choice:''):(saved?.choice||(value.file.resolution==='unresolved'?'local':'manual'));
 $('project-sync-result').value=saved?.text??value.versions.result.text??value.versions.local.text??'';
 $('project-sync-executable').checked=saved?.executable??value.versions.result.executable;
 if(!saved&&value.file.resolution==='unresolved')$('project-sync-result').value=value.versions.local.text||'';
 updateProjectSyncFeedback();
 $('project-sync-confirm').disabled=value.file.resolution==='structure';syncDialog.showModal();
}
$('project-sync-confirm').addEventListener('click',async()=>{
 const detail=projectSyncDetail,key=syncDetailKey();if(!detail)return;rememberSyncDraft();const draft=projectSyncDrafts.get(key);
 if(!draft.choice||draft.choice==='manual'&&Object.values(detail.versions).some(file=>file.limited||file.binary)){
  projectSyncFeedback('请选择要保留的完整版本或删除文件。',true);return
 }
 if(draft.choice==='manual'&&projectSyncMarkers(draft.text).length){updateProjectSyncFeedback();locateProjectSyncConflict();return}
 $('project-sync-confirm').disabled=true;
 projectSyncFeedback('正在确认同步内容…');
 try{
  await request('/api/project-sync',{id:detail.project,action:'confirm',plan:detail.plan.id,revision:detail.plan.revision,path:detail.file.path,choice:draft.choice,text:draft.text,executable:draft.executable});
  if(projectSyncDrafts.get(key)===draft)projectSyncDrafts.delete(key);if(projectSyncDetail===detail)syncDialog.close();toast('已确认，正在自动同步');await poll();
 }catch(error){projectSyncFeedback(error.message+'。你的编辑仍保留。',true)}
 finally{$('project-sync-confirm').disabled=false}
});
function renderProjectFiles(){
 const state=current.project_sync||{},pending=state.pending||[],body=$('evidence-body');
 const stamp=JSON.stringify(['files',projectId,projectSyncTab,state,current.config.automatic_sync,current.config.auto_git]);
 if(stamp===evidenceStamp)return;
 evidenceStamp=stamp;const scroll=body.scrollTop;body.replaceChildren();
 const tabs=node('div','project-sync-tabs');
 for(const [key,label] of [['pending','待同步'],['history','最近同步']]){const button=node('button',key===projectSyncTab?'active':'',label+(key==='pending'&&pending.length?' · '+pending.length:''));button.type='button';button.onclick=()=>{projectSyncTab=key;renderEvidence()};tabs.append(button)}
 body.append(tabs,node('p','project-sync-state',projectSyncText(state)));
 if(state.error)body.append(node('p','extension-error',state.error));
 if(projectSyncTab==='pending'){
  if(!pending.length)body.append(node('p','hint',state.phase==='synced'?'文件内容已同步；Git 提交状态见下方。':state.phase==='git_operation'?'请先完成或中止 Git 操作，文件自动同步随后恢复。':'正在核对两端文件。'));
  for(const row of pending){
   const item=node('button','project-sync-file');item.type='button';item.title=row.path;
   const name=row.path.split('/').pop();item.append(node('strong','',name),node('span','hint',row.path),node('span','tag',!row.resolved?'需要确认':row.local_changed&&row.cloud_changed?'将合并两端修改':row.local_changed?'待上传':'待下载'));
   item.onclick=()=>openProjectSyncFile(row.path).catch(error=>toast(error.message));body.append(item);
  }
 }else{
  if(!(state.history||[]).length)body.append(node('p','hint','完成同步后，记录会保留在这里。'));
  for(const record of state.history||[]){const section=node('details','project-sync-record'),summary=node('summary','',time(record.at,true)+' · '+record.files.length+' 个文件');section.append(summary);for(const file of record.files)section.append(node('p','hint',file.direction+' · '+file.path));body.append(section)}
 }
 const git=node('div','project-sync-git');git.append(node('strong','','Git 提交与分支'),node('p','hint',state.git?.text||'正在核对提交记录'));
 if(state.git?.relation)git.append(node('p','hint','本地独有 '+(state.git.local_ahead||0)+' 个提交 · 云端独有 '+(state.git.cloud_ahead||0)+' 个提交'));
 for(const branch of state.git?.branches||[])git.append(node('p','hint',branch.branch+' · '+branch.text));
 const gitReview=node('button','button small','查看提交与手动合并');gitReview.type='button';gitReview.onclick=()=>openSyncReview('',true).catch(error=>toast(error.message));git.append(gitReview);body.append(git);
 const controls=node('div','project-sync-controls');
 const auto=node('label','hint'),input=document.createElement('input');input.type='checkbox';input.checked=current.config.automatic_sync!==false;
 auto.append(input,document.createTextNode(' 自动同步文件'));input.onchange=async()=>{try{await saveProjectSyncSettings({automatic_sync:input.checked})}catch(e){toast(e.message);input.checked=!input.checked}};
 const gitAuto=node('label','hint'),gitInput=document.createElement('input');gitInput.type='checkbox';gitInput.checked=current.config.auto_git!==false;
 gitAuto.append(gitInput,document.createTextNode(' 安全自动同步两端提交'));gitInput.onchange=async()=>{try{await saveProjectSyncSettings({auto_git:gitInput.checked})}catch(e){toast(e.message);gitInput.checked=!gitInput.checked}};
 controls.append(auto,gitAuto);body.append(controls);body.scrollTop=scroll;
}
function renderProjectSyncStatus(){
 const state=current.project_sync;projectSyncEntry.textContent=projectSyncText(state);projectSyncEntry.dataset.phase=state?.phase||'connecting';
 projectSyncEntry.title='项目同步 · 点击查看待同步文件和最近记录';
 syncBeforeLabel.hidden=current.historical;
 syncBeforeText.textContent=current.config?.automatic_sync===false?'恢复同步后再发送':'同步本地修改后发送';
}
const oldRefreshLabel=$('cfg-auto-refresh')?.closest('label');if(oldRefreshLabel)oldRefreshLabel.hidden=true;

if(current)paintProject();

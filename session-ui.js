'use strict';
let selectedSessionId=new URLSearchParams(location.search).get('session')||'',sessionViewVersion=0;
const nodeClaudeConsole=document.body.classList.contains('wevia-node-claude');
const nativeHistoryAvailable=!nodeClaudeConsole||document.body.dataset.nativeHistory==='available';
const nativeRenameAvailable=!nodeClaudeConsole||document.body.dataset.nativeRename==='available';
const nativeForkAvailable=!nodeClaudeConsole||document.body.dataset.nativeFork==='available';
const sessionDrafts=new Map(),sessionHistory=new Map(),lastSessions=new Map();
let sessionRows=[],sessionRowsProject='',sessionForm=null,nativeEvidenceStamp='',executionVersion=0,newSessionBusy=false;
const sessionPaths=new Set(['/api/project','/api/events','/api/artifact','/api/test-output','/api/rules','/api/message','/api/connect','/api/stop','/api/native-control','/api/native-response','/api/codex-answer','/api/quota-cancel','/api/cancel-test','/api/context-usage','/api/native-task','/api/github-watch-cancel','/api/runtime-settings','/api/runtime-apply','/api/extensions','/api/extension-action','/api/attachment','/api/file-suggestions']);
function sessionRequest(path,payload){
 if(!selectedSessionId||!sessionPaths.has(path.split('?')[0]))return {path,payload};
 if(payload!==undefined)return {path,payload:{...payload,session:payload.session??selectedSessionId}};
 const url=new URL(path,location.origin);if(!url.searchParams.has('session'))url.searchParams.set('session',selectedSessionId);return {path:url.pathname+url.search,payload};
}
function sessionKey(id=selectedSessionId||current?.state.session_id||''){return projectId+':'+id}
function saveSessionDraft(){
 if(!projectId)return;
 const sid=selectedSessionId||current?.state.session_id||'';
 lastSessions.set(projectId,sid);
 sessionDrafts.set(sessionKey(sid),{text:$('message-input').value,mode:messageModes.get(projectId),
  scroll:$('chat').scrollTop,follow:$('follow').checked,sync:$('sync-before-send')?.checked});
}
function clearSentSessionDraft(key,text){if(sessionDrafts.get(key)?.text===text)sessionDrafts.delete(key)}
function switchSessionProject(old,next){saveSessionDraft();selectedSessionId=lastSessions.get(next)||'';sessionViewVersion++;sessionRows=[];sessionRowsProject='';nativeEvidenceStamp=''}
function restoreSessionDraft(identifier=selectedSessionId){
 const draft=sessionDrafts.get(sessionKey(identifier));$('message-input').value=draft?.text||'';$('follow').checked=draft?.follow??true;
 if(draft?.mode)messageModes.set(projectId,draft.mode);else messageModes.delete(projectId);
 if($('sync-before-send'))$('sync-before-send').checked=!!draft?.sync;
 if(typeof renderInputFiles==='function')renderInputFiles();
 return draft;
}
async function selectSession(identifier){
 saveSessionDraft();selectedSessionId=identifier;sessionViewVersion++;stopRealtime();chatStamp='';current=null;nativeEvidenceStamp='';
 const draft=restoreSessionDraft(identifier);
 const url=new URL(location.href);url.searchParams.set('session',identifier);window.history.replaceState(null,'',url);
 $('session-dialog').close();$('session-name').textContent='正在读取会话…';
 while(busy)await new Promise(resolve=>setTimeout(resolve,25));
 await poll();if(draft&&!draft.follow)$('chat').scrollTop=draft.scroll;
}
function combineSessionMessages(history,live){
 const result=history.slice(),byId=new Map(),byContent=new Map(),matched=new Set();
 const contentKey=row=>JSON.stringify([row.native_uuid||row.id,row.kind,row.tool_use_id||row.text]);
 for(let i=history.length-1;i>=0;i--){
  const row=history[i];byId.set(row.id,i);
  const key=contentKey(row);if(!byContent.has(key))byContent.set(key,[]);
  byContent.get(key).push(i);
 }
 for(const row of live){
  let index=byId.get(row.id);
  if(index===undefined&&!row.historical){
   const block=row.native_uuid&&row.stream_key?.match(/:(\d+)$/);
   if(block)index=byId.get(row.native_uuid+':'+block[1]);
   if(index===undefined){
    const candidates=byContent.get(contentKey(row));
    while(candidates?.length&&matched.has(candidates.at(-1)))candidates.pop();
    index=candidates?.pop();
   }
  }
  if(index===undefined){byId.set(row.id,result.length);result.push(row)}
  else{
   if(!row.historical)matched.add(index);
   byId.set(row.id,index);
   if(row===result[index])continue;
   result[index]={...result[index],...row};
   if(!row.historical)delete result[index].historical;
  }
 }
 return result;
}
let mergedHistory=null,mergedMessages=null;
function mergeSessionHistory(){
 if(!current)return;
 const key=sessionKey(current.state.session_id);let history=sessionHistory.get(key);
 if(current.history_page&&(!history||current.history_page.checked_at>history.checked_at)){
  history={...current.history_page,messages:current.messages.filter(row=>row.historical)};
  sessionHistory.set(key,history);
 }
 if(!history?.messages.length){mergedHistory=null;mergedMessages=null;return}
 if(history!==mergedHistory||current.messages!==mergedMessages){
  mergedHistory=history;
  mergedMessages=current.messages=combineSessionMessages(history.messages,current.messages);
 }
}
function renderSessionUI(){
 if(!current)return;
 const identifier=current.state.session_id;
 if(selectedSessionId&&current.route_id&&!current.historical&&identifier&&identifier!==selectedSessionId){selectedSessionId=identifier;sessionViewVersion++;const url=new URL(location.href);url.searchParams.set('session',identifier);window.history.replaceState(null,'',url)}
 const row=sessionRowsProject===projectId?sessionRows.find(r=>r.session_id===identifier):null;
 $('session-name').textContent=current.draft?'新会话':current.session_title||row?.title||'未命名会话';
 $('session-name').title=identifier||'';
 $('session-resume').hidden=!!current.draft||!current.historical&&(current.state.cli_alive!==false||!!current.state.fresh_session);
 $('session-fork').disabled=!nativeForkAvailable||!!current.draft||!identifier||!!current.state.fresh_session;
 $('history-load').disabled=!nativeHistoryAvailable||!!current.draft||!identifier||!!current.state.fresh_session;
 const page=sessionHistory.get(sessionKey(identifier));
 $('history-load').textContent=page?(page.more?'继续加载历史':'历史已全部加载'):'加载原生历史';
 if(page&&!page.more)$('history-load').disabled=true;
 const notice=!nativeHistoryAvailable?'原生历史需要 claude-agent-sdk。可新建或继续织域已管理的会话。':current.historical?'正在浏览历史，其他会话保持运行。点击“继续此会话”可恢复执行。':page?.more?'原生历史按页加载；可继续加载尚未显示的消息。':'';
 $('session-notice').hidden=!notice;$('session-notice').textContent=notice;
 $('send-button').disabled=!!current.historical||messageSending.has(sessionKey(identifier))||(typeof runtimeSelectionSaving==='function'&&runtimeSelectionSaving());
 if(current.historical){$('status-value').textContent='历史预览';$('status-foot').textContent='浏览记录不启动模型';$('send-state').textContent='继续此会话后可发送指令'}
 if(current.draft&&!current.state.cli_alive){$('status-value').textContent='新会话';$('status-foot').textContent='发送首条消息后启动';$('send-state').textContent='尚未发送消息，不会出现在会话历史中'}
 renderNativeContext();
 if(typeof renderRuntimeUI==='function')renderRuntimeUI();
 if(typeof renderUpdatesUI==='function')renderUpdatesUI();
 if(typeof renderInputFiles==='function')renderInputFiles();
 if(typeof renderDesktopUI==='function')renderDesktopUI();
}
async function loadSessionRows(refresh=false){
 const id=projectId;$('sessions-message').textContent='正在读取原生会话…';$('sessions-refresh').disabled=true;
 try{const value=await request('/api/sessions?id='+encodeURIComponent(id)+(refresh?'&refresh=1':''));if(id!==projectId)return;
  sessionRows=value.sessions;sessionRowsProject=id;renderSessionList();renderSessionUI();$('sessions-message').textContent=value.warning||value.sessions.length+' 个会话 · 浏览与管理不调用模型';
 }catch(e){$('sessions-message').textContent=e.message}finally{$('sessions-refresh').disabled=false}
}
function sessionButton(text,action){const button=node('button','button small',text);button.type='button';button.addEventListener('click',action);return button}
function renderSessionList(){
 const needle=$('session-search').value.trim().toLowerCase(),box=$('session-list');box.replaceChildren();
 for(const row of sessionRows){
  if(needle&&!JSON.stringify([row.title,row.summary,row.git_branch,row.session_id]).toLowerCase().includes(needle))continue;
  const card=node('article','session-list-row'),head=node('div','session-list-heading');
  head.append(node('strong','',row.title),node('span','tag '+(row.alive?'green':''),row.alive?(labels[row.phase]||'运行中'):'已保存'));
  const buttons=node('div','session-dialog-actions');
  if(nativeHistoryAvailable||row.route_id)buttons.append(sessionButton('查看',()=>selectSession(row.session_id).catch(e=>toast(e.message))),sessionButton('继续',()=>resumeSession(row.session_id).catch(e=>toast(e.message))));
  if(nativeRenameAvailable)buttons.append(sessionButton('改名',()=>openSessionForm('rename',row.session_id,null,row.title)));
  if(nativeForkAvailable)buttons.append(sessionButton('分叉',()=>openSessionForm('fork',row.session_id)));
  card.append(head,node('div','hint',row.session_id+' · '+(row.git_branch||'未记录分支')+' · '+(row.last_modified?time(new Date(row.last_modified).toISOString(),true):'新会话')),buttons);box.append(card);
 }
 if(!box.children.length)box.append(node('div','empty-state',needle?'没有匹配的会话。':'暂无会话历史，发送首条消息后会自动保存。'));
}
async function newSession(){
 if(newSessionBusy)return;
 if(!projectId){toast('先选择或添加项目文件夹');return}
 const project=projectId;newSessionBusy=true;$('session-new').disabled=true;
 try{
  const value=await request('/api/session-new',{id:project});
  if(projectId!==project)return;
  if(current?.state.session_id===value.session_id&&!current.historical){$('session-dialog').close();$('message-input').focus();return}
  await selectSession(value.session_id);$('message-input').focus();
 }catch(error){toast(error.message)}finally{newSessionBusy=false;$('session-new').disabled=false}
}
function openSessionForm(action,identifier=null,messageId=null,title=''){
 if(action==='new')return newSession();
 sessionForm={action,identifier:identifier||selectedSessionId||current?.state.session_id,messageId,project:projectId,version:sessionViewVersion,busy:false};
 $('session-command-title').textContent={rename:'重命名原生会话',fork:'分叉会话'}[action];
 $('session-command-description').textContent=action==='fork'?(messageId?'继承到这条消息为止的对话历史。':'继承已有对话历史。')+'新旧会话的项目文件仍共享。':'名称保存到原生会话记录，不请求模型生成标题。';
 $('session-command-submit').disabled=false;$('session-title-input').value=title;$('session-title-input').required=action==='rename';$('session-command-message').textContent='';$('session-command-dialog').showModal();
}
async function resumeSession(identifier){
 const project=projectId,version=sessionViewVersion;
 const result=await request('/api/session-resume',{id:project,session:identifier});
 if(project!==projectId||version!==sessionViewVersion)return;
 toast(result.message);await selectSession(result.session_id);
}
function decorateNativeMessage(element,item){
 if(!nativeHistoryAvailable||element.dataset.nativeDecorated)return;element.dataset.nativeDecorated='1';
 if(item.kind==='tool'&&item.tool_use_id){
  element.replaceChildren(sessionButton(item.text||'查看工具调用',()=>openToolDetails(item.tool_use_id).catch(e=>toast(e.message))));
 }else if(nativeForkAvailable&&['user','assistant'].includes(item.kind)&&/^[a-f0-9-]{36}$/i.test(item.native_uuid||'')){
  const author=element.querySelector('.author');if(author){const button=sessionButton('从此处分叉',()=>openSessionForm('fork',item.session_id,item.native_uuid));button.classList.add('message-fork');author.append(button)}
 }
}
function contextData(){
 const derived=current?.activity?.context,native=current?.context;
 if(!native)return derived;
 if(!derived||Date.parse(native.at||'')>=Date.parse(derived.at||''))return native;
 return {...derived,maxTokens:derived.model&&derived.model===native.model?native.maxTokens:null};
}
function renderNativeContext(){
 const data=contextData(),total=data?.totalTokens??data?.total_tokens,max=data?.maxTokens??data?.max_tokens;
 $('native-context-summary').textContent=total==null?'尚无用量数据':compact(total)+' Token'+(max?' / '+compact(max)+' · '+Math.round(total/max*100)+'%':'');
 $('context-bar').style.width=max?Math.min(100,total/max*100)+'%':'0%';
 $('context-description').textContent=data?.source==='native'?'原生 CLI 返回的当前上下文用量；不等于整轮累计 Token。':'最近一次模型输入用量，包含缓存；分类和窗口大小以原生查询结果为准。';
 const box=$('context-categories'),stamp=JSON.stringify(data?.categories||[]);
 if(box.dataset.stamp!==stamp){box.dataset.stamp=stamp;box.replaceChildren();
  const names={system_prompt:'系统提示词',system_tools:'内置工具',mcp_tools:'MCP 工具',mcp_instructions:'MCP 说明',mcp_tools_deferred:'MCP 工具（按需加载）',system_tools_deferred:'内置工具（按需加载）',messages:'对话消息',memory_files:'项目规则与记忆',skills:'技能',agents:'代理',free_space:'剩余空间',autocompact_buffer:'自动压缩预留'};
  for(const row of data?.categories||[]){const line=node('div','context-category');line.append(node('span','',names[row.id]||row.label||row.name||row.id),node('span','',compact(row.tokens||0)));box.append(line)}
 }
 $('context-refresh').disabled=current?.historical||!current?.state.cli_alive;
 $('context-compact').disabled=current?.historical||current?.draft||!current?.state.session_id||!!current?.state.fresh_session;
}
const nativeTaskLabels={running:'运行中',completed:'已完成',failed:'失败',stopped:'已停止',unknown:'未报告'};
function resetNativeEvidence(){nativeEvidenceStamp=''}
function renderNativeEvidence(body){
 const data=current.activity||{tools:[],tasks:[]},watches=current.github_watches||[];
 const stamp=sessionKey()+':'+evidence+':'+JSON.stringify(evidence==='tasks'?[data,watches]:data);
 if(stamp===nativeEvidenceStamp)return;nativeEvidenceStamp=stamp;body.replaceChildren();
 if(evidence==='tools'){
  for(const item of data.tools){
   const row=node('div','test-row'),title=node('div','test-title');title.append(node('strong','',item.name||'工具调用'),node('span','tag '+(item.status==='failed'?'red':item.status==='running'?'blue':'green'),nativeTaskLabels[item.status]||item.status));
   row.append(title,node('div','snapshot',item.id),sessionButton('查看参数与输出',()=>openToolDetails(item.id).catch(e=>toast(e.message))));
   if(item.status==='running'&&!current.historical&&['Bash','Agent','Task'].includes(item.name))row.append(sessionButton('转入后台',()=>operation('/api/native-task',{action:'background',tool_id:item.id}).catch(()=>{})));
   body.append(row);
  }
 }else{
  for(const watch of watches){
   const row=node('div','test-row'),title=node('div','test-title');
   const status={working:'监听中',completed:'已结束',cancelled:'已取消'}[watch.status];
   title.append(node('strong','','GitHub · '+watch.repo),node('span','tag '+(watch.status==='working'?'blue':'green'),status));
   const subject=watch.issue_number?'Issue #'+watch.issue_number:watch.pr_number?'PR #'+watch.pr_number:'';
   const filter=[watch.event,...watch.actions,subject].filter(Boolean).join(' · ');
   row.append(title,node('div','snapshot',filter),node('div','snapshot',(watch.mode==='continuous'?'持续监听':'下一条事件')+' · 截止 '+time(watch.deadline,true)));
   row.append(node('p','hint','匹配 '+watch.matched+' 条'+(watch.mode==='continuous'?' · 已提交 '+watch.delivered+' · 待投递 '+watch.pending:'')));
   if(watch.purpose)row.append(node('p','hint',watch.purpose));
   if(watch.can_cancel&&!current.historical)row.append(sessionButton(watch.status==='working'?'取消监听':'取消待投递事件',()=>operation('/api/github-watch-cancel',{task_id:watch.id}).catch(()=>{})));
   body.append(row);
  }
  for(const item of data.tasks){
   const row=node('div','test-row'),title=node('div','test-title');title.append(node('strong','',item.description||item.id),node('span','tag '+(item.status==='running'?'blue':item.status==='failed'?'red':'green'),nativeTaskLabels[item.status]||item.status));
   row.append(title,node('div','snapshot','执行设备 · '+(item.kind||'原生任务')+' · '+item.id+(item.parent?' · 上级 '+item.parent:'')),sessionButton('查看输出',()=>openTaskOutput(item.id).catch(e=>toast(e.message))));
   const detail=item.detail||{};if(detail.last_tool_name||detail.summary)row.append(node('p','hint',detail.last_tool_name||detail.summary));
   if(item.status==='running'&&!current.historical)row.append(sessionButton('停止任务',()=>operation('/api/native-task',{action:'stop',task_id:item.id}).catch(()=>{})));
   body.append(row);
  }
  if(current.jobs.length)body.append(node('p','hint','验证机任务 '+current.jobs.length+' 项，可在“验证记录”中查看。'));
 }
 if(!body.children.length)body.append(node('div','empty-state',evidence==='tools'?'当前会话尚无工具执行记录。':'当前会话尚无原生后台任务。'));
}
async function openToolDetails(identifier){
 const version=++executionVersion,project=projectId,session=current.state.session_id;
 const dialog=$('execution-dialog'),more=$('execution-more');let offset=0,reading=false;
 $('execution-title').textContent='正在读取工具调用…';$('execution-output').textContent='';$('execution-output').hidden=false;$('execution-images').replaceChildren();$('execution-input').textContent='';$('execution-edit').hidden=true;more.hidden=true;more.disabled=false;more.textContent='继续读取输出';$('execution-arguments').hidden=false;
 if(!dialog.open)dialog.showModal();
 const here=()=>version===executionVersion&&dialog.open;
 const read=async()=>{
  if(reading||!here())return;
  const start=offset;reading=true;more.disabled=true;
  try{
   const value=await request('/api/tool-detail?id='+encodeURIComponent(project)+'&session='+encodeURIComponent(session)+'&tool='+encodeURIComponent(identifier)+'&offset='+start);
   if(!here()||start!==offset)return;
   $('execution-title').textContent=value.name||'工具调用';$('execution-meta').textContent=(nativeTaskLabels[value.status]||value.status)+' · '+(value.duration==null?'耗时未报告':(value.duration/1000).toFixed(2)+' 秒')+(value.exit_code==null?'':' · 退出码 '+value.exit_code);
   $('execution-input').textContent=value.name==='Bash'?value.input.command||JSON.stringify(value.input,null,2):JSON.stringify(value.input,null,2);
   const edit=value.name==='Edit'&&typeof value.input.old_string==='string';$('execution-edit').hidden=!edit;
   if(edit){$('execution-old').textContent=value.input.old_string;$('execution-new').textContent=value.input.new_string||''}
   if(start===0)for(let index=0;index<(value.image_count||0);index++){
    const params=new URLSearchParams({id:project,session,tool:identifier,index}),link=node('a','execution-image');link.href='/api/tool-image?'+params.toString();link.target='_blank';link.rel='noopener';
    const picture=node('img');picture.src=link.href;picture.alt='工具输出图片 '+(index+1);link.append(picture);$('execution-images').append(link);
   }
   const output=$('execution-output');output.textContent+=value.output||'';output.hidden=!output.textContent&&!!value.image_count;
   offset=value.next_offset;more.hidden=value.eof;more.textContent='继续读取输出';
  }catch(error){if(here()){more.hidden=false;more.textContent='重试读取';toast(error.message)}}
  finally{reading=false;if(here())more.disabled=false}
 };
 more.onclick=read;await read();
}
async function openTaskOutput(identifier){
 const version=++executionVersion,project=projectId,session=current.state.session_id;
 const dialog=$('execution-dialog'),more=$('execution-more');let offset=0,placeholder=false,reading=false;
 $('execution-title').textContent='原生任务 '+identifier;$('execution-meta').textContent='执行位置：会话所在设备';$('execution-arguments').hidden=true;$('execution-edit').hidden=true;$('execution-output').textContent='';$('execution-output').hidden=false;$('execution-images').replaceChildren();more.hidden=true;more.disabled=false;
 if(!dialog.open)dialog.showModal();
 const here=()=>version===executionVersion&&dialog.open;
 const read=async()=>{
  if(reading||!here())return;
  const start=offset;reading=true;more.disabled=true;
  try{
   const value=await request('/api/native-task-output?id='+encodeURIComponent(project)+'&session='+encodeURIComponent(session)+'&task='+encodeURIComponent(identifier)+'&offset='+start);
   if(!here()||start!==offset)return;
   if(!value.available||(!value.text&&start===0&&value.eof)){
    if(!placeholder){$('execution-output').textContent=value.available?'任务暂未产生输出，可稍后刷新。':'原生任务尚未提供输出文件，可稍后刷新。';placeholder=true}
   }else{if(placeholder){$('execution-output').textContent='';placeholder=false}$('execution-output').textContent+=value.text||''}
   offset=value.next_offset;more.textContent=value.eof?'刷新输出':'继续读取输出';more.hidden=false;
  }catch(error){if(here()){more.hidden=false;more.textContent='重试读取';toast(error.message)}}
  finally{reading=false;if(here())more.disabled=false}
 };
 more.onclick=read;await read();
}
$('session-browser').addEventListener('click',()=>{$('session-dialog').showModal();loadSessionRows().catch(e=>toast(e.message))});
$('sessions-refresh').addEventListener('click',()=>loadSessionRows(true));$('sessions-close').addEventListener('click',()=>$('session-dialog').close());$('session-search').addEventListener('input',renderSessionList);
$('session-new').addEventListener('click',newSession);$('session-fork').addEventListener('click',()=>openSessionForm('fork'));$('session-resume').addEventListener('click',()=>resumeSession(current.state.session_id).catch(e=>toast(e.message)));
$('session-command-close').addEventListener('click',()=>$('session-command-dialog').close());
$('session-command-form').addEventListener('submit',async e=>{
 e.preventDefault();const action=sessionForm,dialog=$('session-command-dialog');
 const same=()=>sessionForm===action&&projectId===action.project&&sessionViewVersion===action.version;
 const here=()=>same()&&dialog.open;
 if(!action||action.busy||!here())return;
 action.busy=true;$('session-command-submit').disabled=true;$('session-command-message').textContent='正在处理…';
 try{
  const value=await request('/api/session-'+action.action,{id:action.project,session:action.identifier,title:$('session-title-input').value,message_id:action.messageId});
  if(!here())return;
  dialog.close();
  if(action.action==='rename'){await loadSessionRows();if(same())toast('会话名称已保存')}else await selectSession(value.session_id);
 }catch(error){if(here())$('session-command-message').textContent=error.message}
 finally{action.busy=false;if(sessionForm===action)$('session-command-submit').disabled=false}
});
$('history-load').addEventListener('click',async()=>{
 const identifier=current.state.session_id,key=sessionKey(identifier),saved=sessionHistory.get(key);$('history-load').disabled=true;
 try{const value=await request('/api/session-history?id='+encodeURIComponent(projectId)+'&session='+encodeURIComponent(identifier)+'&offset='+(saved?.next_offset||0));sessionHistory.set(key,{...value,messages:combineSessionMessages(saved?.messages||[],value.messages)});if(current?.state.session_id===identifier)await paintProject()}
 catch(e){toast(e.message)}finally{if(current)renderSessionUI()}
});
$('context-refresh').addEventListener('click',async()=>{
 const identifier=current.state.session_id,project=projectId;$('context-refresh').disabled=true;$('context-message').textContent='正在查询原生上下文…';
 try{const value=await request('/api/context-usage',{id:project});if(projectId===project&&current?.state.session_id===identifier){current.context=value.context;renderNativeContext();$('context-message').textContent='已更新'}}catch(e){if(projectId===project&&current?.state.session_id===identifier)$('context-message').textContent=e.message}finally{if(current)renderNativeContext()}
});
$('context-compact').addEventListener('click',()=>$('compact-dialog').showModal());$('compact-close').addEventListener('click',()=>$('compact-dialog').close());
$('compact-form').addEventListener('submit',async e=>{e.preventDefault();$('compact-submit').disabled=true;try{const extra=$('compact-instructions').value;await operation('/api/message',{text:'/compact'+(extra?' '+extra:''),message_mode:'steer'});$('compact-dialog').close()}catch(e){}finally{$('compact-submit').disabled=false}});
$('execution-close').addEventListener('click',()=>{executionVersion++;$('execution-dialog').close()});

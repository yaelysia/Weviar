'use strict';
let extensionScope=null,runtimeBusy=false,extensionsBusy=false,modelPicker=null,runtimeNotice=null;
const modelRefreshes=new Set();
const effortNames={'':'默认',low:'低',medium:'中',high:'高',xhigh:'更高',max:'最高'};
function currentRuntime(){const value=current?.runtime;return value?.session_id===current?.state.session_id&&(value?.generation??null)===(current?.state.native?.generation??null)?value:{}}
function nativeCatalog(){return current?.activity?.native||{}}
function runtimeTarget(){return {id:projectId,session:current.state.session_id}}
function sameRuntime(scope){return !!scope&&scope.id===projectId&&scope.session===current?.state.session_id}
function acceptRuntime(value,scope){if(sameRuntime(scope)){current.runtime=value;renderRuntimeUI()}}
function sessionModelCatalog(mode='runtime'){const native=nativeCatalog(),fresh=current?.model_catalog;return mode==='runtime'&&current?.state.cli_alive&&native.models?.length&&(!fresh?.models?.length||(native.claude_code_version&&fresh.cli_version&&native.claude_code_version!==fresh.cli_version))}
function availableModels(mode='runtime'){const native=nativeCatalog(),fresh=current?.model_catalog;return !sessionModelCatalog(mode)&&fresh?.models?.length?fresh.models:native.models?.length?native.models:[]}
function findModel(value,mode='runtime'){const models=availableModels(mode);return models.find(m=>m.value===value)||models.find(m=>m.value!=='default'&&m.resolvedModel===value)||models.find(m=>m.resolvedModel===value)}
function modelName(value){const model=findModel(value);return value==='default'?'默认':model?.displayName||value||'默认'}
function runtimeSelection(){
 if(!current?.state.cli_alive){
  const fresh=current?.state.fresh_session||!current?.state.session_id;
  const planned=currentRuntime().planned||(current?.state.launch_pending||fresh?current?.state.launch_settings:null)||{};
  const saved=fresh?current?.config:currentRuntime().applied||current?.state;
  return {model:('model' in planned?planned.model:saved?.model)||'default',effort:('effort' in planned?planned.effort:saved?.effort)||''};
 }
 const applied=currentRuntime().applied;return {model:applied?.model||current?.state.model||current?.config.model||'default',effort:applied?applied.effort||'':current?.state.effort??current?.config.effort??''};
}
function runtimeSelectionDisabled(){return !!current?.historical||current?.state.phase==='stopping'||(!current?.state.cli_alive&&current?.state.phase==='starting')}
function runtimeSelectionSaving(){return runtimeBusy&&sameRuntime(runtimeNotice?.scope)}
function effortLevels(model,mode='runtime'){const entry=findModel(model,mode);return entry?.supportsEffort===false?[]:entry?.supportedEffortLevels||[]}
function renderProjectEffort(model,selected){
 const levels=['',...effortLevels(model,'project')];
 if(selected&&!levels.includes(selected))levels.push(selected);
 const select=$('cfg-effort'),stamp=JSON.stringify(levels);
 if(select.dataset.levels!==stamp){
  select.replaceChildren(...levels.map(value=>{const option=document.createElement('option');option.value=value;option.textContent=value||'CLI 默认';return option}));
  select.dataset.levels=stamp;
 }
 select.value=selected||'';
}
function renderRuntimeUI(){
 if(!current)return;
 renderProjectEffort($('cfg-model').value,$('cfg-effort').value);
 const selection=runtimeSelection(),disabled=runtimeSelectionDisabled();
 $('runtime-open').disabled=disabled||runtimeBusy;$('runtime-effort-open').disabled=disabled||runtimeBusy||!effortLevels(selection.model).length;
 $('extensions-open').disabled=!!current.historical||!current.state.cli_alive;
 $('runtime-open').textContent=modelName(selection.model)+' ▾';$('runtime-effort-open').textContent=(effortNames[selection.effort]||selection.effort)+' ▾';
 $('runtime-open').title=disabled?'会话正在启动、停止或处于历史预览':'选择模型';$('runtime-effort-open').title='调整思考强度';
 $('model-value').textContent=modelName(selection.model);
 if(!current.state.cli_alive)$('model-foot').textContent=(selection.effort||'模型默认')+' · 下次启动生效';
 else if(currentRuntime().applied)$('model-foot').textContent=(selection.effort||'模型默认')+' · 当前会话已回读';
 $('send-button').disabled=!!current.historical||runtimeSelectionSaving()||messageSending.has(sessionKey())||(typeof uploadsPending==='function'&&uploadsPending());
 const notice=sameRuntime(runtimeNotice?.scope)?runtimeNotice:null,error=notice?notice.error:currentRuntime().settings_read_error;
 $('runtime-notice').hidden=!notice?.text&&!error;$('runtime-message').textContent=notice?.text||error||'';
 $('runtime-notice').classList.toggle('error',!!error);$('runtime-refresh').hidden=!error;$('runtime-refresh').disabled=runtimeBusy;
 if(modelPicker&&(!sameRuntime(modelPicker.scope)||(modelPicker.mode==='runtime'&&disabled)))closeModelPicker();
 if(modelPicker){const stamp=JSON.stringify(availableModels(modelPicker.mode));if(stamp!==modelPicker.catalogStamp)renderModelOptions(true);renderModelCatalogStatus()}
}
function positionModelPicker(){
 if(!modelPicker)return;const panel=$('runtime-picker'),anchor=modelPicker.anchor.getBoundingClientRect(),width=Math.min(280,window.innerWidth-16);
 panel.style.width=width+'px';const height=panel.getBoundingClientRect().height;
 panel.style.left=Math.max(8,Math.min(window.innerWidth-width-8,anchor.right-width))+'px';
 panel.style.top=Math.max(8,anchor.top-height-8>=8?anchor.top-height-8:Math.min(anchor.bottom+8,window.innerHeight-height-8))+'px';
}
function closeModelPicker(focus=false){
 const previous=modelPicker;modelPicker=null;$('runtime-picker').hidePopover();
 for(const id of ['runtime-open','runtime-effort-open','cfg-model-choose'])$(id).setAttribute('aria-expanded','false');
 if(focus)previous?.anchor.focus();
}
function renderModelCatalogStatus(){
 if(!modelPicker)return;const catalog=current.model_catalog||{},models=modelPicker.kind==='model',refreshing=catalog.refreshing||modelRefreshes.has(projectId);
 $('runtime-models-refresh').hidden=!models;$('runtime-models-refresh').disabled=!!refreshing;$('runtime-models-refresh').textContent=refreshing?'刷新中…':'刷新';
 const oldSession=models&&sessionModelCatalog(modelPicker.mode)&&catalog.cli_version&&nativeCatalog().claude_code_version!==catalog.cli_version;
 const note=$('runtime-models-status');note.hidden=!models;note.textContent=models?(catalog.error?'刷新失败：'+catalog.error:oldSession?'此会话仍运行 CLI '+nativeCatalog().claude_code_version+'；停止并继续会话后可用新版模型。':catalog.cli_version?'CLI '+catalog.cli_version:refreshing?'正在读取原生模型目录…':availableModels(modelPicker.mode).length?'':'原生模型目录尚未就绪。'):'';
}
async function refreshModelCatalog(force=false){
 if(!current||modelRefreshes.has(projectId))return;const id=projectId,previous=current.model_catalog;modelRefreshes.add(id);renderModelCatalogStatus();
 try{const value=await request('/api/models-refresh',{id,force});if(id===projectId&&current&&value.model_catalog&&(current.model_catalog===previous||(value.model_catalog.checked_at||0)>(current.model_catalog?.checked_at||0)))current.model_catalog=value.model_catalog}
 catch(error){if(id===projectId&&current)current.model_catalog={...current.model_catalog,error:error.message}}
 finally{modelRefreshes.delete(id);if(id===projectId)renderRuntimeUI()}
}
function renderModelOptions(preserve=false){
 if(!modelPicker)return;const picker=modelPicker,selection=picker.mode==='project'?{model:$('cfg-model').value,effort:$('cfg-effort').value}:runtimeSelection();
 const list=$('runtime-options'),focused=Array.from(list.children).indexOf(document.activeElement),cursorValue=preserve?picker.rows[focused>=0?focused:picker.cursor]?.value:null,scroll=list.scrollTop||0;
 const chosen=picker.kind==='model'?(findModel(selection.model,picker.mode)?.value||selection.model):selection.effort;
 picker.catalogStamp=JSON.stringify(availableModels(picker.mode));
 picker.rows=picker.kind==='model'?availableModels(picker.mode).map(model=>({value:model.value,label:model.value==='default'?'默认':model.displayName||model.value,detail:model.value==='default'?'推荐模型':''})):['',...effortLevels(selection.model,picker.mode)].map(value=>({value,label:effortNames[value]||value}));
 const previousIndex=preserve?picker.rows.findIndex(row=>row.value===cursorValue):-1;picker.cursor=previousIndex>=0?previousIndex:Math.max(0,picker.rows.findIndex(row=>row.value===chosen));
 list.replaceChildren(...picker.rows.map((row,index)=>{
  const button=node('button','model-option');button.type='button';button.setAttribute('role','menuitemradio');button.setAttribute('aria-checked',String(row.value===chosen));button.tabIndex=index===picker.cursor?0:-1;
  const label=node('span','model-option-label');label.append(node('span','',row.label));if(row.detail)label.append(node('small','',row.detail));
  button.append(label,node('span','model-check',row.value===chosen?'✓':''));button.addEventListener('click',()=>chooseModelOption(index));return button;
 }));
 $('runtime-picker-title').textContent=picker.kind==='model'?'选择模型':'思考强度';$('runtime-custom').hidden=picker.kind!=='model';
 if(!preserve){$('runtime-custom').open=false;$('runtime-custom-model').value=''}else{list.scrollTop=scroll;if(focused>=0)list.children[picker.cursor]?.focus()}
 renderModelCatalogStatus();if(preserve)positionModelPicker();
}
function openModelPicker(mode='runtime',kind='model'){
 if(!current||runtimeBusy||(mode==='runtime'&&runtimeSelectionDisabled()))return;
 const anchor=$(mode==='project'?'cfg-model-choose':kind==='model'?'runtime-open':'runtime-effort-open');
 if(modelPicker?.anchor===anchor){closeModelPicker();return}
 closeModelPicker();(anchor.closest('dialog[open]')||document.body).append($('runtime-picker'));
 modelPicker={mode,kind,anchor,scope:runtimeTarget(),rows:[],cursor:0};renderModelOptions();
 anchor.setAttribute('aria-expanded','true');$('runtime-picker').showPopover();positionModelPicker();$('runtime-options').children[modelPicker.cursor]?.focus();
 if(kind==='model')refreshModelCatalog();
}
async function applyRuntimeSelection(settings,scope){
 if(runtimeBusy)return;runtimeBusy=true;runtimeNotice={scope,text:'effort' in settings?'正在切换思考强度为'+(effortNames[settings.effort||'']||settings.effort)+'…':'正在切换模型…'};renderRuntimeUI();
 try{
  const value=await request('/api/runtime-apply',{...scope,settings});
  if(sameRuntime(scope)){acceptRuntime(value.runtime,scope);runtimeNotice=null}
 }catch(error){runtimeNotice={scope,text:error.message,error:true}}
 finally{runtimeBusy=false;renderRuntimeUI()}
}
function chooseModelOption(index){
 if(!modelPicker||runtimeBusy)return;const picker=modelPicker,row=picker.rows[index];if(!row)return;
 const settings=picker.kind==='model'?{model:row.value}:{effort:row.value||null};
 if(picker.kind==='model'){
  const previous=picker.mode==='project'?$('cfg-effort').value:runtimeSelection().effort;
  if(previous&&!effortLevels(row.value,picker.mode).includes(previous))settings.effort=null;
 }
 closeModelPicker(true);
 if(picker.mode==='project'){
  if(sameRuntime(picker.scope)){$('cfg-model').value=settings.model;if('effort' in settings)$('cfg-effort').value='';settingsMessage('模型已选入表单，点击“保存项目设置”生效')}
  return;
 }
 return applyRuntimeSelection(settings,picker.scope);
}
function modelKeyboard(event){
 if(!modelPicker||event.isComposing||!['ArrowDown','ArrowUp','Home','End','Enter',' ','Escape'].includes(event.key))return;
 event.preventDefault();event.stopPropagation();
 if(event.key==='Escape'){closeModelPicker(true);return}
 if(event.key==='Enter'||event.key===' ')return chooseModelOption(modelPicker.cursor);
 modelPicker.cursor=event.key==='Home'?0:event.key==='End'?modelPicker.rows.length-1:Math.max(0,Math.min(modelPicker.rows.length-1,modelPicker.cursor+(event.key==='ArrowDown'?1:-1)));
 Array.from($('runtime-options').children).forEach((row,index)=>row.tabIndex=index===modelPicker.cursor?0:-1);
 $('runtime-options').children[modelPicker.cursor]?.focus();
}
async function refreshRuntime(){
 if(runtimeBusy||!current||current.historical||!current.state.cli_alive)return;const scope=runtimeTarget();runtimeBusy=true;runtimeNotice={scope,text:'正在读取当前设置…'};renderRuntimeUI();
 try{const value=await request('/api/runtime-settings',scope);if(sameRuntime(scope)){acceptRuntime(value.runtime,scope);runtimeNotice=null}}
 catch(error){runtimeNotice={scope,text:error.message,error:true}}
 finally{runtimeBusy=false;renderRuntimeUI()}
}
$('runtime-open').addEventListener('click',()=>openModelPicker());$('runtime-effort-open').addEventListener('click',()=>openModelPicker('runtime','effort'));
$('cfg-model-choose').addEventListener('click',()=>openModelPicker('project'));$('runtime-options').addEventListener('keydown',modelKeyboard);$('runtime-refresh').addEventListener('click',refreshRuntime);
$('runtime-models-refresh').addEventListener('click',()=>refreshModelCatalog(true));
$('runtime-picker').addEventListener('toggle',event=>{if(event.newState==='closed'&&modelPicker)closeModelPicker()});
$('runtime-custom').addEventListener('toggle',positionModelPicker);
$('runtime-custom-form').addEventListener('submit',event=>{
 event.preventDefault();if(!modelPicker)return;const value=$('runtime-custom-model').value.trim();if(!value)return;
 const index=modelPicker.rows.length;modelPicker.rows.push({value});chooseModelOption(index);
});
window.addEventListener('resize',positionModelPicker);
window.addEventListener('scroll',event=>{if(modelPicker&&!$('runtime-picker').contains(event.target))closeModelPicker()},true);
const mcpStatusNames={connected:'已连接',failed:'连接失败','needs-auth':'需要认证',pending:'连接中',disabled:'已禁用'};
function extensionCard(title,detail){const card=node('article','extension-card');card.append(node('strong','',title));if(detail)card.append(node('p','hint',detail));return card}
function renderExtensions(){
 if(!sameRuntime(extensionScope))return;
 const runtime=currentRuntime(),catalog=nativeCatalog(),servers=$('extension-servers');servers.replaceChildren();
 for(const server of runtime.mcp_servers||catalog.mcp_servers||[]){
  const card=extensionCard(server.name,[server.scope||server.source,server.serverInfo?.version&&'版本 '+server.serverInfo.version].filter(Boolean).join(' · '));
  card.append(node('span','tag '+(server.status==='connected'?'green':server.status==='failed'?'red':''),mcpStatusNames[server.status]||server.status||'未报告'));
  if(server.error)card.append(node('p','extension-error',server.error));
  const button=sessionButton('重新连接',()=>extensionOperation('reconnect',server.name,button));card.append(button);
  const tools=node('details','extension-tools'),summary=node('summary','',server.tools?'工具 '+server.tools.length+' 项':'工具列表尚未报告');tools.append(summary);
  for(const tool of server.tools||[]){const line=node('div','extension-tool');line.append(node('strong','',tool.name),node('p','hint',tool.description||''));tools.append(line)}card.append(tools);servers.append(card);
 }
 if(!servers.children.length)servers.append(node('p','hint','尚未返回 MCP 服务。'));
 const skills=$('extension-skills');skills.replaceChildren();
 for(const entry of runtime.skills||catalog.skills||[]){
  const skill=typeof entry==='string'?{name:entry}:entry,card=extensionCard(skill.display_name||skill.name,[skill.source,skill.state==='on'?'已启用':skill.state,skill.tokens!=null?compact(skill.tokens)+' Token':null].filter(Boolean).join(' · '));
  if(skill.description){const detail=node('details'),summary=node('summary','','功能说明');detail.append(summary,node('p','hint',skill.description));card.append(detail)}skills.append(card);
 }
 if(!skills.children.length)skills.append(node('p','hint','尚未返回技能列表。'));
 const plugins=$('extension-plugins');plugins.replaceChildren();
 for(const plugin of runtime.plugins||catalog.plugins||[]){const card=extensionCard(plugin.name,'版本：'+(plugin.version||'原生未报告')+' · '+(plugin.source||plugin.path||'来源未报告'));if(plugin.error)card.append(node('p','extension-error',plugin.error));plugins.append(card)}
 if(!plugins.children.length)plugins.append(node('p','hint','原生未返回已加载插件。'));
 if(runtime.plugin_errors)plugins.prepend(node('p','extension-error','原生重载报告 '+runtime.plugin_errors+' 个加载错误。'));
}
async function refreshExtensions(){
 if(extensionsBusy||!extensionScope)return;extensionsBusy=true;const scope=extensionScope;$('extensions-refresh').disabled=true;$('extensions-message').textContent='正在读取原生连接状态与技能…';
 try{const value=await request('/api/extensions',scope);if(sameRuntime(scope)){acceptRuntime(value.runtime,scope);renderExtensions();$('extensions-message').textContent='已更新 · 查询不调用模型'}}catch(e){$('extensions-message').textContent=e.message}finally{extensionsBusy=false;$('extensions-refresh').disabled=false}
}
async function extensionOperation(action,server,button){
 if(extensionsBusy)return;extensionsBusy=true;button.disabled=true;$('extensions-refresh').disabled=true;const scope=extensionScope;$('extensions-message').textContent='原生操作处理中…';
 try{const value=await request('/api/extension-action',{...scope,action,server});if(sameRuntime(scope)){acceptRuntime(value.runtime,scope);renderExtensions();$('extensions-message').textContent=value.message}await poll()}
 catch(e){$('extensions-message').textContent=e.message}finally{extensionsBusy=false;button.disabled=false;$('extensions-refresh').disabled=false}
}
$('extensions-open').addEventListener('click',()=>{if(!current||current.historical||!current.state.cli_alive)return;extensionScope=runtimeTarget();$('extensions-dialog').showModal();renderExtensions();refreshExtensions()});
$('extensions-close').addEventListener('click',()=>$('extensions-dialog').close());$('extensions-refresh').addEventListener('click',refreshExtensions);
$('skills-reload').addEventListener('click',()=>extensionOperation('reload-skills',null,$('skills-reload')));$('plugins-reload').addEventListener('click',()=>extensionOperation('reload-plugins',null,$('plugins-reload')));

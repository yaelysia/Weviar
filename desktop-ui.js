'use strict';
// Layout owns presentation only. Session, sync and model actions remain native modules.
const classicDesktop=!document.body.classList.contains('wevia-node-claude');
const desktopPrefsKey='claude-workbench.desktop-layout';
if(classicDesktop){
 const brand=$('classic-desktop-brand'), newSession=$('session-new'), history=$('session-browser');
 brand.hidden=false;
 newSession.className=history.className='sidebar-new';
 brand.after(newSession,history);
 $('pigeons-open').textContent='协作中控台';
 $('connection-text').parentElement.before($('workspace-settings'),$('pigeons-open'),$('updates-open'));
}
let desktopPrefs={},desktopCatalogLoading=false,desktopCatalogAttempt='',desktopCatalogNext=0,desktopSessionStamp='';
try{desktopPrefs=JSON.parse(localStorage.getItem(desktopPrefsKey)||'{}')}catch(_){}
function saveDesktopPrefs(){try{localStorage.setItem(desktopPrefsKey,JSON.stringify(desktopPrefs))}catch(_){}}
function desktopRail(open,persist=true){document.body.classList.toggle('rail-open',open);$('desktop-details').setAttribute('aria-expanded',String(open));if(persist){desktopPrefs.rail=open;saveDesktopPrefs()}placeDesktopMetrics()}
function desktopSidebar(){
 if(window.innerWidth<=760)document.body.classList.toggle('sidebar-open');
 else{const collapsed=document.body.classList.toggle('sidebar-collapsed');desktopPrefs.sidebarCollapsed=collapsed;saveDesktopPrefs()}
 $('sidebar-toggle').setAttribute('aria-expanded',String(window.innerWidth<=760?document.body.classList.contains('sidebar-open'):!document.body.classList.contains('sidebar-collapsed')));
}
function closeMobileSidebar(){document.body.classList.remove('sidebar-open');if(window.innerWidth<=760)$('sidebar-toggle').setAttribute('aria-expanded','false')}
function openDesktopSettings(){closeMobileSidebar();$('workspace-settings-dialog').showModal()}
function showDesktopEvidence(kind){desktopRail(true);const tab=document.querySelector('[data-evidence="'+kind+'"]');if(tab)tab.click()}
function renderDesktopStatus(){
 if(!current)return;
 $('desktop-status').textContent=$('status-value').textContent;$('desktop-status').dataset.working=String(current.state.phase==='working'&&current.state.connected!==false);
 $('desktop-usage-value').textContent=$('quota-value').textContent;
 renderResetCards(index?.quota);
}
let resetBrowserBusy=false;
const resetBrowserButtons=['reset-cards-open','reset-cards-proxy','reset-cards-close'].map($);
if(!classicDesktop){
 document.querySelector('[data-evidence="tools"]').click();
 const routes=(document.body.dataset.browserRoutes||'').split(' ').filter(Boolean);
 resetBrowserButtons[0].hidden=!routes.includes('direct');
 resetBrowserButtons[1].hidden=!routes.includes('proxy');
 resetBrowserButtons[2].hidden=!routes.length;
 if(!routes.length)$('reset-cards-browser-status').textContent='当前执行账户尚未配置 VPS 浏览器入口。';
 const install=node('button','button','安装用户级 Claude Code MCP');
 install.type='button';
 install.onclick=async()=>{
  install.disabled=true;
  try{toast((await request('/api/install-user-mcp',{})).message)}
  catch(error){toast(error.message)}
  finally{install.disabled=false}
 };
 $('settings').append(install);
}
async function resetCardsBrowser(route){
 const close=route===null;
 if(resetBrowserBusy)return;const view=close?null:window.open('about:blank','_blank');
 if(!close&&!view){$('reset-cards-browser-status').textContent='请允许协作台打开远程浏览器窗口后重试。';return}
 if(view)view.opener=null;
 resetBrowserBusy=true;for(const button of resetBrowserButtons)button.disabled=true;
 $('reset-cards-browser-status').textContent=close?'正在关闭 VPS 浏览器…':(route==='proxy'?'正在通过代理连接 VPS 浏览器…':'正在直连 VPS 浏览器…');
 try{const value=await request(close?'/api/reset-cards-browser-close':'/api/reset-cards-browser',close?{}:{route});if(view&&!view.closed)view.location.replace(value.url);$('reset-cards-browser-status').textContent=value.message}
 catch(error){if(view&&!view.closed)view.close();$('reset-cards-browser-status').textContent=error.message}
 finally{resetBrowserBusy=false;for(const button of resetBrowserButtons)button.disabled=false}
}
$('reset-cards-open').addEventListener('click',()=>resetCardsBrowser('direct'));
$('reset-cards-proxy').addEventListener('click',()=>resetCardsBrowser('proxy'));
$('reset-cards-close').addEventListener('click',()=>resetCardsBrowser(null));
$('pigeons-open').addEventListener('click',async()=>{
 if(document.body.classList.contains('wevia-node-claude')){
  window.open('http://127.0.0.1:18769/','_blank','noopener');
  return;
 }
 const button=$('pigeons-open');
 const view=window.open('about:blank','_blank');
 if(view)view.opener=null;
 button.disabled=true;
 try{
  const value=await request('/api/pigeons',{action:'open_nodes'});
  if(view&&!view.closed)view.location.replace(value.url);
  else window.location.assign(value.url);
 }catch(error){if(view&&!view.closed)view.close();toast(error.message)}
 finally{button.disabled=false}
});
function renderDesktopSessions(){
 if(!current)return;const sid=current.state.session_id,rows=sessionRowsProject===projectId?sessionRows.filter(row=>!current.draft||row.session_id!==sid):[];
 if(sid&&!current.draft&&!rows.some(row=>row.session_id===sid))rows.unshift({session_id:sid,title:current.session_title||'未命名会话',alive:current.state.cli_alive});
 const selected=rows.find(row=>row.session_id===sid);if(selected){selected.alive=current.state.cli_alive;selected.phase=current.state.phase;if(current.session_title)selected.title=current.session_title}
 const stamp=JSON.stringify([projectId,sid,rows.map(row=>[row.session_id,row.title,row.alive,row.phase])]);if(stamp===desktopSessionStamp)return;desktopSessionStamp=stamp;
 const list=$('desktop-sessions');list.replaceChildren();
 for(const row of rows){
  const button=node('button','sidebar-session'+(row.session_id===sid?' active':''));button.type='button';button.setAttribute('aria-current',row.session_id===sid?'true':'false');button.title=row.title||'已保存会话';
  button.append(node('span','session-dot'+(row.alive?' running':'')),node('span','',row.title||'未命名会话'));
  button.addEventListener('click',async()=>{closeMobileSidebar();if(row.session_id===current?.state.session_id)return;try{await selectSession(row.session_id)}catch(error){toast(error.message)}});list.append(button);
 }
 if(!rows.length)list.append(node('p','sidebar-note','新建会话，开始这个项目。'));
}
async function loadDesktopSessions(refresh=false){
 if(!projectId||desktopCatalogLoading||(!refresh&&desktopCatalogAttempt===projectId&&Date.now()<desktopCatalogNext))return;
 const id=projectId;desktopCatalogAttempt=id;desktopCatalogNext=Date.now()+30000;desktopCatalogLoading=true;
 try{await loadSessionRows(refresh)}finally{desktopCatalogLoading=false;if(projectId!==id)loadDesktopSessions();else renderDesktopSessions()}
}
function renderDesktopUI(){
 if(!current)return;
 for(const option of $('project-select').options){const project=index?.projects.find(row=>row.id===option.value);if(project)option.textContent=project.name}
 $('desktop-environment-name').textContent=current.config.host==='local'?(document.body.dataset.executionDevice||'当前执行节点'):'SSH · '+(current.config.host||'VPS');$('desktop-environment-path').textContent=current.config.workspace;
 if($('desktop-files-count'))$('desktop-files-count').textContent=$('file-count').textContent;$('desktop-log-back').hidden=view!=='log';
 $('interrupt-button').hidden=current.historical||current.state.phase!=='working';
 $('project-path').title=current.config.workspace;
 const helper=$('message-mode-hint').textContent;$('message-mode').title=helper;
 renderDesktopStatus();renderDesktopSessions();loadDesktopSessions();
}
let desktopToolGroups=new Map(),desktopToolGroupContext='';
function desktopConversationRows(rows,context){
 if(context!==desktopToolGroupContext){desktopToolGroups.clear();desktopToolGroupContext=context}
 const result=[],used=new Set();let anchor='leading';
 for(let i=0;i<rows.length;){
  if(!rows[i].classList.contains('tool')){anchor=rows[i];result.push(rows[i++]);continue}
  const batch=[];while(i<rows.length&&rows[i].classList.contains('tool'))batch.push(rows[i++]);
  if(batch.length<3){result.push(...batch);continue}
  let group=desktopToolGroups.get(anchor);
  if(!group){const box=node('details','tool-group'),summary=node('summary'),count=node('span'),body=node('div','tool-group-body');summary.append(count);box.append(summary,body);group={box,count,body};desktopToolGroups.set(anchor,group)}
  const label=batch.length+' 项工具操作';if(group.count.textContent!==label)group.count.textContent=label;
  reconcileChat(group.body,batch);result.push(group.box);used.add(anchor);
 }
 for(const key of desktopToolGroups.keys())if(!used.has(key))desktopToolGroups.delete(key);
 return result;
}
// Move the existing controls rather than duplicating forms, IDs or event handlers.
const desktopActionMenu=$('desktop-actions'),oldHeading=document.querySelector('#conversation>.section-heading');
const desktopTabs=oldHeading.querySelector('.tabs');desktopActionMenu.append(desktopTabs);
for(const id of ['session-fork','rules-button'])desktopActionMenu.append($(id));
const sessionTools=$('desktop-session-tools');
for(const [id,icon] of [['native-commands','file'],['history-load','clock'],['extensions-open','grid'],['connect-button','refresh'],['stop-button','stop']]){
 const control=$(id);
 if(classicDesktop){desktopActionMenu.append(control);continue}
 const symbol=document.createElementNS('http://www.w3.org/2000/svg','svg'),use=document.createElementNS('http://www.w3.org/2000/svg','use');
 symbol.setAttribute('class','icon');symbol.setAttribute('aria-hidden','true');use.setAttribute('href','#i-'+icon);symbol.append(use);control.prepend(symbol);
 if(id==='connect-button')sessionTools.append(node('span','desktop-grow'));
 sessionTools.append(control);
}
const deviceName=document.body.dataset.executionDevice;
if(deviceName){
 $('desktop-execution-device').textContent='执行设备 · '+deviceName;
 $('desktop-side-device').textContent='独立节点控制台 · '+deviceName+'。项目和会话保留在执行设备。';
}
const leading=node('div','composer-leading');
const modeLabel=$('message-mode').parentElement;
$('native-mode').setAttribute('aria-label','权限模式');$('native-mode').title='Claude Code 原生权限模式';
for(const option of $('native-mode').options)option.textContent=({auto:'自动审核',default:'询问',acceptEdits:'自动编辑',plan:'计划模式'})[option.value]||option.textContent;
$('message-mode').setAttribute('aria-label','发送方式');$('message-mode').options[0].textContent='引导';$('message-mode').options[1].textContent='排队';
$('attach-files').textContent='+';$('attach-files').title='添加图片或文件，也可以粘贴或拖入';$('attach-files').setAttribute('aria-label','添加图片或文件');
leading.append($('attach-files'),$('native-mode'),$('message-mode'));document.querySelector('.composer-footer').prepend(leading);modeLabel.remove();
$('interrupt-button').textContent='■';$('interrupt-button').setAttribute('aria-label','中断当前回复');$('interrupt-button').title='中断当前回复';document.querySelector('.composer-actions').insertBefore($('interrupt-button'),$('send-button'));
$('send-button').textContent=classicDesktop?'↑':'↑ 发送';$('send-button').setAttribute('aria-label','发送指令');$('send-button').title='发送指令';
$('message-input').placeholder='继续这个项目…  / 命令  ·  @ 文件';
const statusWrap=node('div');statusWrap.append($('output-state'),$('send-state'));
const consoleFooter=document.querySelector('.console-footer');consoleFooter.prepend(statusWrap);if(!classicDesktop)document.body.append(consoleFooter);
const composerHelp=document.querySelector('.composer-footer>div:not(.composer-leading):not(.composer-actions)');if(composerHelp)composerHelp.remove();
// One live set of metric elements, shared by the detail rail and popover.
const desktopMetrics=document.querySelector('.metrics'),quotaControl=$('quota-button');
const usageContent=$('desktop-usage-content'),usagePopover=$('desktop-usage');
const railUsage=node('div','desktop-rail-usage'),railUsageTitle=node('h3','','使用情况');
railUsage.append(railUsageTitle);
$('desktop-rail-context').after(railUsage);
function placeDesktopMetrics(){
 const target=usagePopover.matches(':popover-open')||!document.body.classList.contains('rail-open')?usageContent:railUsage;
 if(desktopMetrics.parentElement!==target){
  if(target===usageContent)target.prepend(desktopMetrics,quotaControl);
  else target.append(desktopMetrics,quotaControl);
 }
}
usagePopover.addEventListener('toggle',placeDesktopMetrics);
placeDesktopMetrics();
$('desktop-rail-context').append($('context-panel'));
$('desktop-detail-meta').append($('session-label'),$('updated-label'));
$('workspace-settings-dialog').append($('settings'));
const resume=$('session-resume');document.querySelector('.desktop-title').append(resume);
oldHeading.remove();document.querySelector('#conversation>.session-meta').remove();document.querySelector('.session-toolbar').remove();
$('desktop-log-back').addEventListener('click',()=>document.querySelector('[data-view="chat"]').click());
for(const button of document.querySelectorAll('[data-view]'))button.addEventListener('click',renderDesktopUI);
$('sidebar-toggle').addEventListener('click',desktopSidebar);$('sidebar-backdrop').addEventListener('click',closeMobileSidebar);
$('workspace-settings').addEventListener('click',openDesktopSettings);$('desktop-settings-close').addEventListener('click',()=>$('workspace-settings-dialog').close());
$('desktop-details').addEventListener('click',()=>desktopRail(!document.body.classList.contains('rail-open')));$('desktop-evidence-close').addEventListener('click',()=>desktopRail(false));
$('desktop-files')?.addEventListener('click',()=>showDesktopEvidence('files'));
$('desktop-actions').addEventListener('click',event=>{if(event.target.closest('button'))$('desktop-actions').hidePopover()});
$('desktop-usage-open').addEventListener('click',()=>{renderDesktopStatus();placeDesktopMetrics()});
$('desktop-session-refresh').addEventListener('click',()=>loadDesktopSessions(true));
for(const id of ['session-new','session-browser','add-project','updates-open'])$(id).addEventListener('click',closeMobileSidebar);
function desktopRoute(){if(location.hash==='#settings')openDesktopSettings();if(location.hash==='#evidence')desktopRail(true,false)}
window.addEventListener('hashchange',desktopRoute);
window.addEventListener('resize',()=>{closeMobileSidebar();if(window.innerWidth>760)$('sidebar-toggle').setAttribute('aria-expanded',String(!document.body.classList.contains('sidebar-collapsed')))});
document.body.classList.toggle('sidebar-collapsed',!!desktopPrefs.sidebarCollapsed);
$('sidebar-toggle').setAttribute('aria-expanded',String(window.innerWidth>760&&!desktopPrefs.sidebarCollapsed));
desktopRail(desktopPrefs.rail??window.innerWidth>=1300,false);desktopRoute();
if(current)renderDesktopUI();

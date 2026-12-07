'use strict';
let updateScope=null,updateRequestBusy=false,updateSettingsLoaded=false,updateError='';
const updatePhases={checking:'正在检测官方版本…',available:'有新版本可更新',up_to_date:'已安装当前频道的最新版本',starting:'正在启动原生更新器…',queued:'更新任务已创建',installing:'正在下载并安装，请稍候…',verifying:'已安装，正在检查版本和原生控制协议…',complete:'更新成功，安装版本与控制协议已验证',error:'操作未完成'};
function renderUpdatesUI(){
 if(!current)return;const value=current.updates||{},active=['checking','starting','queued','installing','verifying'].includes(value.phase);
 $('updates-open').textContent=value.update_available&&!active?'版本与更新 · 有新版':'版本与更新';
 if(updateScope!==projectId){if($('updates-dialog').open)$('updates-dialog').close();return}
 $('updates-installed').textContent=value.installed_version||'尚未检测';
 $('updates-running').textContent=current.state.cli_alive?(nativeCatalog().claude_code_version||'尚未报告'):(current.state.phase==='starting'?'正在启动':'会话未运行');
 $('updates-available').textContent=value.available_version||'尚未检测';$('updates-channel').textContent='官方 '+(value.channel||'latest');
 const error=updateError||value.error;
 $('updates-status').textContent=(updatePhases[value.phase]||'尚未检测版本')+(error?'：'+error:'');
 $('updates-status').className=error?'extension-error':'';
 $('updates-detail').textContent=[value.checked_at&&'上次检测 '+new Date(value.checked_at*1000).toLocaleString(),value.settings?.auto_check&&value.next_check_at&&'下次自动检测 '+new Date(value.next_check_at*1000).toLocaleString(),value.connection_error&&'连接暂不可用，正在恢复更新进度：'+value.connection_error].filter(Boolean).join(' · ');
 $('updates-check').disabled=active||updateRequestBusy;$('updates-install').disabled=active||updateRequestBusy||!value.update_available||value.installation!=='native';
 $('updates-path').textContent=value.resolved_executable||value.executable||'';$('updates-log').textContent=(value.log_truncated?'[显示日志末尾]\n':'')+(value.log||'暂无更新日志');
 if(!updateSettingsLoaded){$('updates-auto').checked=value.settings?.auto_check??true;$('updates-hours').value=value.settings?.interval_hours??6;updateSettingsLoaded=true}
}
async function updateAction(path){
 if(updateRequestBusy||!projectId||updateScope!==projectId)return;const id=projectId;updateRequestBusy=true;updateError='';renderUpdatesUI();
 try{const result=await request(path,{id});if(id===projectId){current.updates=result.updates;renderUpdatesUI()}}
 catch(error){if(id===projectId)updateError=error.message}
 finally{updateRequestBusy=false;renderUpdatesUI()}
}
$('updates-open').addEventListener('click',()=>{if(!current)return;updateScope=projectId;updateSettingsLoaded=false;renderUpdatesUI();$('updates-dialog').showModal();if(!current.updates?.checked_at&&!['checking','starting','installing','queued','verifying'].includes(current.updates?.phase))updateAction('/api/cli-update-check')});
$('updates-close').addEventListener('click',()=>$('updates-dialog').close());
$('updates-check').addEventListener('click',()=>updateAction('/api/cli-update-check'));
$('updates-install').addEventListener('click',()=>updateAction('/api/cli-update-install'));
$('updates-settings').addEventListener('submit',async event=>{
 event.preventDefault();const id=updateScope;if(id!==projectId)return;
 const settings={auto_check:$('updates-auto').checked,interval_hours:Number($('updates-hours').value)};
 try{const value=await request('/api/cli-update-settings',{id,settings});if(id===projectId){current.updates=value.updates;$('updates-settings-message').textContent='已保存';renderUpdatesUI()}}
 catch(error){$('updates-settings-message').textContent=error.message}
});

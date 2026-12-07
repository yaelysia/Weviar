'use strict';
let cacheStamp='',cacheBodyStamp='',cacheSelected=new Set(),cacheRevision='',cacheProject='';
function cacheBytes(value){const n=Number(value)||0;return n>=1073741824?(n/1073741824).toFixed(2)+' GB':n>=1048576?(n/1048576).toFixed(1)+' MB':(n/1024).toFixed(1)+' KB'}
function cacheSelection(){
 const entries=current?.cache_management?.report?.entries||[],bytes=entries.filter(row=>cacheSelected.has(row.id)).reduce((sum,row)=>sum+row.bytes,0);
 $('cache-clean').textContent=cacheSelected.size?'清理所选 '+cacheSelected.size+' 项 · 约 '+cacheBytes(bytes):'清理所选';
 $('cache-clean').disabled=!!current?.cache_management?.busy||!cacheSelected.size;
}
function renderCaches(){
 const value=current?.cache_management||{},report=value.report,stamp=JSON.stringify([projectId,value]);
 if(stamp===cacheStamp)return;cacheStamp=stamp;
 if(projectId!==cacheProject||report?.revision!==cacheRevision){cacheProject=projectId;cacheRevision=report?.revision;cacheSelected.clear()}
 $('cache-scan').disabled=!!value.busy;
 $('cache-status').textContent=value.busy?({queued:'已排队',scanning:'正在统计',cleaning:'正在清理'}[value.stage]||'正在处理')+(value.item?' · '+value.item:''):value.error?value.error:report?'扫描于 '+time(report.scanned_at,true):'按需扫描本机缓存，不会访问 VPS 或调用模型。';
 const contentStamp=JSON.stringify([projectId,report?.revision,value.busy,value.removed,value.skipped]);
 if(contentStamp===cacheBodyStamp){cacheSelection();return}cacheBodyStamp=contentStamp;
 const body=$('cache-body');body.replaceChildren();
 if(report){
  body.append(node('p','cache-summary','已统计 '+cacheBytes(report.total_bytes)+' · 可清理约 '+cacheBytes(report.cleanable_bytes)));
  body.append(node('p','hint',report.location+'。占用按分配空间估算；硬链接或写时复制可能使实际释放量不同。'));
  const list=node('div','cache-list');
  for(const row of report.entries){
   const item=node('label','cache-row'),check=node('input');check.type='checkbox';check.disabled=!row.cleanable||!!value.busy;check.checked=cacheSelected.has(row.id);
   check.addEventListener('change',()=>{if(check.checked)cacheSelected.add(row.id);else cacheSelected.delete(row.id);cacheSelection()});
   const text=node('div');text.append(node('strong','',row.name),node('div','hint',row.reason));text.title=row.path;
   item.append(check,text,node('span','cache-size',cacheBytes(row.bytes)));list.append(item)
  }body.append(list);
 }
 if(value.removed?.length)body.append(node('p','hint','本次已清理 '+value.removed.length+' 项。验证日志与结果仍可查看。'));
 if(value.skipped?.length){const skipped=node('div','extension-error');for(const row of value.skipped)skipped.append(node('p','',row.name+'：'+row.reason));body.append(skipped)}
 cacheSelection();
}
async function cacheAction(action){
 const id=projectId,report=current?.cache_management?.report;
 try{
  const value=await request('/api/caches',{id,action,revision:report?.revision,items:[...cacheSelected]});
  if(projectId===id){current.cache_management=value;renderCaches()}
 }catch(error){toast(error.message)}
}
const cacheSection=node('section','cache-section');cacheSection.id='cache-section';
const cacheHeading=node('div','usage-heading');cacheHeading.append(node('h3','','缓存与验证材料'));
for(const [id,text] of [['cache-scan','扫描占用'],['cache-clean','清理所选']]){const button=node('button','button',text);button.type='button';button.id=id;cacheHeading.append(button)}
const cacheHint=node('p','hint','只清理勾选且重新确认空闲的缓存。清理验证快照会移除该次测试的源码/数据副本，日志和结果保留。当前基线、未完成同步、Git 历史及未确认用途的目录保留。');
const cacheStatus=node('p','hint');cacheStatus.id='cache-status';cacheStatus.setAttribute('role','status');const cacheBody=node('div');cacheBody.id='cache-body';
cacheSection.append(cacheHeading,cacheHint,cacheStatus,cacheBody);$('settings').append(cacheSection);
$('cache-scan').addEventListener('click',()=>cacheAction('scan'));$('cache-clean').addEventListener('click',()=>cacheAction('clean'));

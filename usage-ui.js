'use strict';
// Counts come from native transcript message usage, never partial transport events.
let usagePeriod='cycle',usageStamp='';
function tokenNumber(value){return Number(value||0).toLocaleString('zh-CN')}
function usageTable(rows,key,label){
 const table=node('table','usage-table'),head=node('tr');
 for(const text of [label,'合计','缓存读取','输出'])head.append(node('th','',text));table.append(head);
 for(const row of rows){const tr=node('tr');for(const text of [row[key],tokenNumber(row.total_tokens),tokenNumber(row.cache_read_input_tokens),tokenNumber(row.output_tokens)])tr.append(node('td','',text));table.append(tr)}return table;
}
function renderTokenUsage(){
 const value=current?.usage_ledger||{},report=value.report,stamp=JSON.stringify([value,usagePeriod]);
 if(usageStamp===stamp)return;usageStamp=stamp;
 $('usage-refresh').disabled=!!value.refreshing;
 const status=$('usage-status');status.textContent=value.refreshing?'正在从 VPS 汇总原生日志…':value.error?'查询失败，保留上次统计：'+value.error:report?'更新于 '+time(report.checked_at,true):'尚未统计；查询不会调用模型。';
 const body=$('usage-ledger-body');body.replaceChildren();if(!report)return;
 const period=report.periods.find(row=>row.id===usagePeriod)||report.periods[0];if(!period)return;
 const grid=node('div','usage-token-grid');
 for(const [label,key] of [['Token 合计','total_tokens'],['新输入','input_tokens'],['缓存写入','cache_creation_input_tokens'],['缓存读取','cache_read_input_tokens'],['输出（含思考）','output_tokens']]){
  const item=node('div');item.append(node('span','hint',label),node('strong','',tokenNumber(period[key])));grid.append(item)
 }body.append(grid);
 body.append(node('p','hint',time(period.start,true)+' — '+time(period.end,true)+' · '+period.messages+' 次模型回复'));
 const scope=node('p','hint','仅统计这台 VPS 的 Claude Code；不包含网页、桌面或其他设备。同一回复的重复日志已去重，缓存分类互不重复。');body.append(scope);
 if(period.partial_coverage)body.append(node('p','hint','日志覆盖不完整：当前可追溯到 '+(report.earliest_at?time(report.earliest_at,true):'暂无记录')+'，不能据此推算固定周 Token 上限。'));
 body.append(node('p','hint','订阅额度按模型、上下文等综合计算，Token 合计不能直接换算成额度百分比。'));
 const details=node('details'),summary=node('summary','','按模型与日期查看');details.append(summary,usageTable(period.models,'model','模型'),usageTable(period.days,'day','日期'));body.append(details);
 if(value.quota_error)body.append(node('p','hint','额度查询暂不可用，Token 统计仍可用：'+value.quota_error));
}
const usageSection=node('section','token-ledger');usageSection.id='token-ledger';
const usageHead=node('div','usage-heading');usageHead.append(node('h3','','Token 用量'));
const usageSelect=node('select','select');usageSelect.id='usage-period';usageSelect.setAttribute('aria-label','Token 统计周期');
for(const [value,label] of [['cycle','订阅周周期'],['week','本周一至今'],['today','今天'],['seven_days','最近七天']]){const option=node('option','',label);option.value=value;usageSelect.append(option)}
const usageRefresh=node('button','button small','更新统计');usageRefresh.id='usage-refresh';usageHead.append(usageSelect,usageRefresh);
const usageStatus=node('p','hint');usageStatus.id='usage-status';const usageBody=node('div');usageBody.id='usage-ledger-body';usageSection.append(usageHead,usageStatus,usageBody);
$('desktop-usage-content').append(usageSection);
usageSelect.addEventListener('change',()=>{usagePeriod=usageSelect.value;renderTokenUsage()});
usageRefresh.addEventListener('click',async()=>{usageRefresh.disabled=true;try{const value=await request('/api/token-usage',{});if(current)current.usage_ledger=value;renderTokenUsage()}catch(error){toast(error.message);usageRefresh.disabled=false}});
$('desktop-usage').addEventListener('toggle',event=>{if(event.newState==='open'){renderTokenUsage();if(!current?.usage_ledger?.report&&!current?.usage_ledger?.refreshing)usageRefresh.click()}});

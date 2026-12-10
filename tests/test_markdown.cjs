// Checks the renderer configuration used by the actual conversation page.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const MarkdownIt = require('../vendor/markdown-it.min.js');
const page = fs.readFileSync(__dirname + '/../dashboard.html', 'utf8');
for (const script of page.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)) new vm.Script(script[1]);
const config = page.split('\n').filter(line => line.startsWith('const markdown=') || line.startsWith('markdown.renderer.rules.link_open='));
assert.equal(config.length, 2);
const renderer = vm.runInNewContext(config.join('\n') + '\nmarkdown;', {window: {markdownit: MarkdownIt}});
const html = renderer.render('# 标题\n\n**强调** 和 `code`\n\n- 项目一\n- 项目二\n\n```python\nprint("中文")\n```\n\n| 列 | 值 |\n| --- | --- |\n| A | B |\n');
for (const element of ['<h1>', '<strong>', '<code>', '<ul>', '<pre>', '<table>']) assert.ok(html.includes(element), element);
assert.ok(html.includes('language-python'));
assert.ok(renderer.render('<script>alert(1)</script>').includes('&lt;script&gt;'));
assert.ok(!renderer.render('<img src=x onerror=alert(1)>').includes('<img'));
assert.ok(!renderer.render('[bad](javascript:alert(1))').includes('href="javascript:'));
const link = renderer.render('[文档](https://example.com)');
assert.ok(link.includes('target="_blank"'));
assert.ok(link.includes('rel="noopener noreferrer"'));
function fakeElement() {
  return {childNodes: [], textContent: '', listeners: {},
    append(...nodes) {for(const node of nodes){if(node.parentNode)node.parentNode.removeChild(node);node.parentNode=this;this.childNodes.push(node);}},
    replaceChildren(...nodes) {for(const node of this.childNodes)node.parentNode=null;this.childNodes=[];this.append(...nodes);},
    removeChild(node) {const index=this.childNodes.indexOf(node);assert.ok(index>=0);this.childNodes.splice(index,1);node.parentNode=null;return node;},
    insertBefore(node,before) {if(node.parentNode)node.parentNode.removeChild(node);const index=before===null?this.childNodes.length:this.childNodes.indexOf(before);assert.ok(index>=0);node.parentNode=this;this.childNodes.splice(index,0,node);},
    addEventListener(name, action) {this.listeners[name] = action;},
    get firstChild() {return this.childNodes[0];}};
}
async function checkIncrementalChat(){
 const box=fakeElement(),follow=fakeElement();follow.checked=false;box.scrollTop=0;box.scrollHeight=1000;box.clientHeight=200;
 let formatted=0;
 const state={projectId:'one',view:'chat',chatStamp:'',current:{messages:Array.from({length:30},(_,i)=>({id:String(i),kind:'assistant',text:'body '+i})),state:{}},
   $:id=>id==='chat'?box:follow,node:()=>fakeElement(),time:()=>'',renderDelivery:()=>{},
   messageBody:()=>{formatted++;return fakeElement();}};
 vm.createContext(state);vm.runInContext(page.slice(page.indexOf('function chatAtBottom('),page.indexOf('\nfunction renderEvidence(')),state);
 await state.renderChat();const first=box.childNodes[0];assert.equal(formatted,30);
 for(let i=0;i<10;i++){state.current.state.partial_text='stream '+i;await state.renderChat();assert.equal(box.childNodes[0],first)}
 assert.equal(formatted,40,'Only the streaming bubble should parse Markdown');
 await state.renderChat();assert.equal(formatted,40,'Unchanged refresh must do no rendering');
 state.current.state.partial_text='STREAM 9';await state.renderChat();assert.equal(formatted,41,'Same-length text changes must be rendered');
 state.current.messages.shift();state.current.messages.push({id:'new',kind:'assistant',text:'next'});state.current.state.partial_text='';
 const next=box.childNodes[1];await state.renderChat();assert.equal(box.childNodes[0],next);assert.equal(box.childNodes.length,30);
 assert.equal(formatted,42);
}
async function checkConditionalRequests(){
 const calls=[],replies=[{status:200,ok:true,headers:new Map([['ETag','tag'],['X-Workbench-Now','one']]),json:async()=>({state:{last_poll_at:'old'},now:'old'})},
   {status:304,ok:false,headers:new Map([['X-Workbench-Now','two'],['X-Workbench-Poll-At','new']]),json:()=>{throw Error('304 has no JSON body')}}];
 const state={token:'fixture',fetch:async(path,options)=>{calls.push({path,options});return replies.shift()}};
 vm.createContext(state);vm.runInContext(page.slice(page.indexOf('const responseCache='),page.indexOf('\nlet detailVersion=')),state);
 const first=await state.request('/api/project?id=one'),second=await state.request('/api/project?id=one');
 assert.equal(second,first);assert.equal(calls[1].options.headers['If-None-Match'],'tag');
 assert.equal(second.now,'two');assert.equal(second.state.last_poll_at,'new');
}
function checkDesktopToolGroups(){
 const source=fs.readFileSync(__dirname+'/../desktop-ui.js','utf8');
 const state={node:(tag,cls='',text='')=>{const row=fakeElement();row.className=cls;row.textContent=text;row.classList={contains:name=>row.className.split(' ').includes(name)};return row}};
 vm.createContext(state);
 vm.runInContext(page.slice(page.indexOf('function reconcileChat('),page.indexOf('\nasync function renderChat(')),state);
 vm.runInContext(source.slice(source.indexOf('let desktopToolGroups='),source.indexOf('// Move the existing controls')),state);
 const tools=Array.from({length:5},()=>state.node('div','message tool','Bash'));
 let rows=state.desktopConversationRows(tools.slice(0,3),'project:session-a');const group=rows[0];assert.equal(rows.length,1);assert.equal(group.childNodes[1].childNodes.length,3);
 group.open=true;rows=state.desktopConversationRows(tools,'project:session-a');assert.equal(rows[0],group);assert.equal(group.open,true,'Streaming updates retain the expanded tool group');
 const first=group.childNodes[1].firstChild;state.desktopConversationRows(tools,'project:session-a');assert.equal(group.childNodes[1].firstChild,first,'An unchanged frame does not rebuild tool rows');
 rows=state.desktopConversationRows(tools.slice(1),'project:session-a');assert.equal(rows[0],group,'Sliding the message window retains the leading group');assert.equal(group.open,true);
 const text=state.node('div','message assistant','reply');rows=state.desktopConversationRows([tools[0],tools[1],text,tools[2]],'project:session-a');assert.equal(rows.length,4,'Short tool sequences and assistant messages retain their order');
 rows=state.desktopConversationRows(tools,'project:session-b');assert.notEqual(rows[0],group,'Group state is scoped to its session');
}
async function checkLogViewRace(){
 const box=fakeElement(),follow=fakeElement();follow.checked=false;box.scrollTop=0;box.scrollHeight=100;box.clientHeight=100;let complete;
 const state={projectId:'one',view:'log',chatStamp:'',current:{messages:[],state:{session_id:'a'}},$:id=>id==='chat'?box:follow,node:()=>fakeElement(),time:()=>'',renderDelivery:()=>{},messageBody:()=>fakeElement(),request:()=>new Promise(resolve=>complete=resolve)};
 vm.createContext(state);vm.runInContext(page.slice(page.indexOf('function chatAtBottom('),page.indexOf('\nfunction renderEvidence(')),state);
 const pending=state.renderChat();state.view='chat';await state.renderChat();const chat=box.firstChild;complete({text:'delayed log response'});await pending;
 assert.equal(box.firstChild,chat,'A late log request cannot replace the conversation after switching back');
 state.view='log';const second=state.renderChat(),waiting=box.firstChild;state.current=null;complete({text:'previous project log'});await second;
 assert.equal(box.firstChild,waiting,'Switching projects while logs load does not render stale output or throw');
}
function checkEvidenceAndBackgroundRefresh(){
 const elements=new Map();let rebuilds=0,now=100000,polls=0;const events={};
 const state={projectId:'one',evidence:'files',current:{changes:[],jobs:[]},
   $:id=>{if(!elements.has(id)){const el=fakeElement();if(id==='evidence-body'){const replace=el.replaceChildren;el.replaceChildren=function(...nodes){rebuilds++;replace.apply(this,nodes)}}elements.set(id,el)}return elements.get(id)},
   node:()=>fakeElement()};
 vm.createContext(state);vm.runInContext(page.slice(page.indexOf("let evidenceStamp="),page.indexOf('\nasync function showValidationLog(')),state);
 state.evidence='tests';state.renderEvidence();state.renderEvidence();assert.equal(rebuilds,1);
 state.evidence='tools';state.renderEvidence();
 state.evidence='tests';state.renderEvidence();assert.equal(rebuilds,2);
 Object.assign(state,{Date:{now:()=>now},document:{hidden:true,addEventListener:(name,action)=>events[name]=action},window:{addEventListener:()=>{}},liveReady:false,lastLiveAt:0,paintProject:()=>{},stopRealtime:()=>{},poll:()=>{polls++},setInterval:()=>{},renderQuotaWait:()=>{}});
 const start=page.indexOf('let lastRefreshAt=');vm.runInContext(page.slice(start,page.indexOf('</script>',start)),state);
 assert.equal(polls,1);now+=1000;state.refreshPage();assert.equal(polls,1);
 now+=30000;state.refreshPage();assert.equal(polls,2);
 state.document.hidden=false;events.visibilitychange();assert.equal(polls,3,'Returning to the page must immediately refresh');
 state.liveReady=true;state.lastLiveAt=now;now+=1000;state.refreshPage();assert.equal(polls,3,'Healthy push must suppress the three-second polling path');
}
async function checkRealtime(){
 const elements=new Map(),sources=[];let renders=0;
 class FakeSource{constructor(url){this.url=url;this.listeners={};sources.push(this)}addEventListener(name,action){this.listeners[name]=action}close(){this.closed=true}}
 const state={EventSource:FakeSource,projectId:'one',current:null,index:{quota:null},token:'old',liveSource:null,liveProject:'',liveReady:false,lastLiveAt:0,painting:false,repaint:false,
   document:{hidden:false},$:id=>{if(!elements.has(id))elements.set(id,{style:{}});return elements.get(id)},newerQuota:(next,old)=>next||old,
   renderSummary:()=>{},renderQuota:()=>{},renderEvidence:()=>{},renderNative:()=>{},renderMessageMode:()=>{},renderChat:async()=>{renders++},renderDelivery:()=>{},toast:e=>{throw Error(e)}};
 vm.createContext(state);vm.runInContext(page.slice(page.indexOf('function stopRealtime('),page.indexOf('\nasync function choose(')),state);
 state.connectRealtime('one');const source=sources[0];
 const snapshot={id:'one',state:{phase:'working',last_usage:{large:'preserve'},obsolete:true},messages:[],jobs:[],changes:[],config:{},pending_message_ids:[],now:'now',csrf:'new-token',quota:{checked_at:'now'}};
 source.listeners.snapshot({data:JSON.stringify(snapshot)});await Promise.resolve();
 assert.equal(state.token,'new-token');assert.equal(state.liveReady,true);assert.equal(state.current.id,'one');
 source.listeners.update({data:JSON.stringify({now:'next',state_update:{set:{partial_text:'实时🙂'},remove:['obsolete']}})});await Promise.resolve();
 assert.equal(state.current.state.partial_text,'实时🙂');assert.equal(state.current.state.last_usage.large,'preserve');assert.ok(!('obsolete' in state.current.state));
 source.onerror();assert.equal(state.liveReady,false);
 source.listeners.snapshot({data:JSON.stringify({...snapshot,csrf:'renewed-token'})});await Promise.resolve();
 assert.equal(state.liveReady,true);assert.equal(state.token,'renewed-token');
 assert.ok(source.url.includes('message_deltas=1'));
 const rows=[{id:'head',text:'旧'},{id:'tail',text:'正文🙂'}];
 source.listeners.update({data:JSON.stringify({messages:rows})});
 // Native history and an HTTP poll may independently change what is rendered.
 state.current.messages=[{id:'native-only'},...rows];
 source.listeners.update({data:JSON.stringify({messages_append:{length:2,after:'tail',drop:1,rows:[{id:'next',text:'继续🙂'}]}})});
 assert.deepEqual(Array.from(state.current.messages,row=>row.id),['tail','next']);
 source.listeners.update({data:JSON.stringify({messages_append:{length:2,after:'wrong',drop:0,rows:[]}})});
 assert.equal(source.closed,true);assert.equal(sources.length,2);
 sources[1].listeners.snapshot({data:JSON.stringify({...snapshot,messages:[{id:'recovered'}]})});
 assert.equal(state.current.messages[0].id,'recovered');
 state.projectId='two';state.connectRealtime('two');assert.equal(source.closed,true);
 source.listeners.update({data:JSON.stringify({state_update:{set:{partial_text:'wrong project'},remove:[]}})});
 assert.notEqual(state.current.state.partial_text,'wrong project');assert.equal(sources.length,3);assert.ok(renders>0);
}
async function checkScroll() {
  const box = fakeElement(), follow = fakeElement();
  box.clientHeight = 200;
  Object.defineProperty(box, 'scrollHeight', {get() {return 100 + this.childNodes.length * 500;}});
  let scrollTop = 0;
  Object.defineProperty(box, 'scrollTop', {get() {return scrollTop;},set(value) {
    scrollTop = Math.max(0, Math.min(value, this.scrollHeight - this.clientHeight));}});
  box.append(fakeElement(), fakeElement()); box.scrollTop = 900; follow.checked = true;
  const state = {box, follow, projectId: 'fixture', view: 'chat', chatStamp: '',
    current: {messages: [{id:'1',kind:'event',text:'one'}, {id:'2',kind:'event',text:'two'}],state:{}},
    $: id => id === 'chat' ? box : follow, node: () => fakeElement(),
    request: async () => ({text:'log'}), encodeURIComponent, renderDelivery: () => {}};
  const source = page.slice(page.indexOf('function chatAtBottom('), page.indexOf('\nfunction renderEvidence('));
  vm.createContext(state); vm.runInContext(source, state);
  await state.renderChat();
  state.current.messages.push({id:'3',kind:'event',text:'new'});
  await state.renderChat(); assert.equal(box.scrollTop, box.scrollHeight - box.clientHeight);
  box.scrollTop = 200; box.listeners.scroll(); assert.equal(follow.checked, false);
  await state.renderChat(); assert.equal(box.scrollTop, 200);
  state.current.messages.push({id:'4',kind:'event',text:'new'});
  await state.renderChat(); assert.equal(box.scrollTop, 200);
  box.scrollTop = box.scrollHeight - box.clientHeight; box.listeners.scroll();
  assert.equal(follow.checked, true);
  state.current.messages.push({id:'5',kind:'event',text:'new'});
  await state.renderChat(); assert.equal(box.scrollTop, box.scrollHeight - box.clientHeight);
  follow.checked = false; box.scrollTop = 300; state.view = 'log';
  await state.renderChat(); assert.equal(box.scrollTop, 300);
  box.scrollTop = 100; await state.renderChat(); assert.equal(box.scrollTop, 100);
  follow.checked = true; follow.listeners.change(); assert.equal(box.scrollTop, box.scrollHeight - box.clientHeight);
}
function checkDelivery() {
  const elements = new Map();
  const state = {$: id => {if(!elements.has(id))elements.set(id,{style:{}});return elements.get(id);},
    renderSummary:()=>{elements.get('status-value').textContent='正在处理'},
    current: {state:{phase:'queued',connected:true,last_poll_at:'2026-11-06T10:00:00Z'},
      pending_message_ids:['pending'],now:'2026-11-06T10:02:00Z'}};
  const source = page.slice(page.indexOf('function renderDelivery('),page.indexOf('\nfunction chatAtBottom('));
  vm.createContext(state);vm.runInContext(source,state);state.renderDelivery();
  assert.equal(elements.get('status-value').textContent,'连接无响应');
  assert.ok(elements.get('send-state').textContent.includes('待发送'));
  state.current.pending_message_ids=[];
  Object.assign(state.current.state,{phase:'working',last_poll_at:state.current.now,cli_confirmed_at:state.current.now});
  state.renderDelivery();assert.ok(elements.get('send-state').textContent.includes('已送达'));assert.equal(elements.get('status-value').textContent,'正在处理','A fresh heartbeat clears the stale connection label');
  state.current.messages=[{id:'uncertain',delivery_state:'uncertain'}];
  state.renderDelivery();assert.ok(elements.get('send-state').textContent.includes('结果未知'));
  state.current.messages=[];state.current.awaiting_cli_ids=['submitted'];
  state.renderDelivery();assert.ok(elements.get('send-state').textContent.includes('等待 CLI 确认'));
  state.current.awaiting_cli_ids=[];
  state.time = () => '04:40';state.current.config = {auto_resume_on_limit:true};
  state.current.state.phase='quota_wait';
  state.current.state.quota_wait={next_check_at:1793997615,cancelled:false};
  state.renderDelivery();assert.equal(elements.get('status-value').textContent,'等待额度恢复');
  assert.equal(elements.get('quota-wait-notice').hidden,false);
  assert.ok(elements.get('quota-wait-detail').textContent.includes('下次自动续接核验'));
  assert.ok(elements.get('send-state').textContent.includes('由 CLI 判断额度'));
  state.current.pending_message_ids=['manual'];state.renderDelivery();
  assert.ok(elements.get('send-state').textContent.includes('直接交给 CLI'));
  assert.ok(!elements.get('send-state').textContent.includes('等待额度恢复'));
  state.current.pending_message_ids=[];
  state.current.config.auto_resume_on_limit=false;state.renderDelivery();
  assert.equal(elements.get('status-value').textContent,'自动续接已暂停');
  assert.ok(elements.get('quota-wait-detail').textContent.includes('新指令直接交给 CLI'));
  state.current.config.auto_resume_on_limit=true;
  state.current.state.quota_wait.cancelled=true;state.current.state.phase='quota_paused';
  state.renderDelivery();assert.equal(elements.get('quota-cancel').hidden,true);
  assert.equal(elements.get('status-value').textContent,'自动续接已暂停');
}
function checkMessageMode() {
  const elements=new Map(),state={projectId:'one',current:{config:{}},
    $:id=>{if(!elements.has(id))elements.set(id,{});return elements.get(id);}};
  const source=page.slice(page.indexOf('const messageModes='),page.indexOf('\nfunction time('));
  vm.createContext(state);vm.runInContext(source+'\nthis.modes=messageModes;',state);
  state.renderMessageMode();assert.equal(elements.get('message-mode').value,'steer');
  assert.ok(elements.get('message-mode-hint').textContent.includes('同一轮'));
  state.modes.set('one','queue');state.renderMessageMode();
  assert.equal(elements.get('message-mode').value,'queue');
  assert.ok(elements.get('message-mode-hint').textContent.includes('本轮任务结束后'));
  state.projectId='two';state.renderMessageMode();assert.equal(elements.get('message-mode').value,'steer');
  state.current.config.message_mode='queue';state.renderMessageMode();assert.equal(elements.get('message-mode').value,'queue');
  assert.ok(page.includes('message_mode:mode'));
  assert.ok(page.includes('id="cfg-message-mode"'));
}
function checkQuota() {
  const elements=new Map(),state={
    $:id=>{if(!elements.has(id))elements.set(id,{style:{}});return elements.get(id);},
    time:value=>value,
    index:{quota:{checked_at:'2026-11-09T00:33:00Z',usage:{five_hour:{utilization:0,resets_at:null},seven_day:{utilization:43,resets_at:'2026-11-11T09:00:00Z'}}}},
    current:{now:'2026-11-09T00:35:00Z',config:{auto_resume_on_limit:false},pending_message_ids:[],state:{phase:'quota_paused',quota_wait:{detected_at:'2026-11-07T21:31:00Z',reset_at:1794089400,next_check_at:1794089415,cancelled:false},last_rate_limit:{rateLimitType:'five_hour',status:'rejected',resetsAt:1794089400,unifiedWindows:{five_hour:{status:'rejected',utilization:1,resetsAt:1794089400}}}}}
  };
  const meter=page.slice(page.indexOf('function quotaStamp('),page.indexOf('\nfunction renderSummary('));
  const delivery=page.slice(page.indexOf('function renderDelivery('),page.indexOf('\nfunction chatAtBottom('));
  vm.createContext(state);vm.runInContext(meter+'\n'+delivery,state);
  for(let frame=0;frame<4;frame++){
    state.renderQuota();state.renderDelivery();
    assert.equal(elements.get('quota-value').textContent,'0%','Historical pause must not overwrite queried usage');
    assert.equal(elements.get('weekly-value').textContent,'43%');
  }
  assert.equal(elements.get('quota-wait-title').textContent,'自动续接已暂停，任务已保留');
  const future=Date.parse('2026-11-09T02:00:00Z')/1000;
  state.current.state.last_rate_limit_at='2026-11-09T00:34:00Z';
  state.current.state.last_rate_limit.unifiedWindows.five_hour.resetsAt=future;
  state.renderQuota();assert.equal(elements.get('quota-value').textContent,'100%','A newer CLI observation is still respected');
  const older=state.index.quota,newer={checked_at:'2026-11-09T00:35:00Z',usage:{five_hour:{utilization:27.5,resets_at:'2026-11-09T02:00:00Z'}}};
  state.index.quota=state.newerQuota(newer,older);
  state.renderQuota();state.renderDelivery();assert.equal(elements.get('quota-value').textContent,'27.5%');
  state.index.quota=state.newerQuota(older,state.index.quota);
  state.renderQuota();assert.equal(elements.get('quota-value').textContent,'27.5%','Late polling response cannot roll back a manual query');
  state.current.state.last_rate_limit.unifiedWindows.five_hour.resetsAt=1794089400;
  state.index.quota=null;state.renderQuota();state.renderDelivery();
  assert.equal(elements.get('quota-value').textContent,'—','An expired CLI window is not current usage');
  state.index.quota={checked_at:'2026-11-09T00:00:00Z',usage:{five_hour:{utilization:100,resets_at:'2026-11-09T00:30:00Z'}}};
  state.renderQuota();assert.equal(elements.get('quota-value').textContent,'—','Expired query windows also need a fresh observation');
}
checkQuota();
checkDelivery();
checkMessageMode();
checkEvidenceAndBackgroundRefresh();
checkDesktopToolGroups();
Promise.all([checkScroll(),checkIncrementalChat(),checkConditionalRequests(),checkRealtime(),checkLogViewRace()]).then(() => console.log('MARKDOWN_SCROLL_DELIVERY_QUOTA_INCREMENTAL_CACHE_REALTIME_DESKTOP_GROUPS_CHECK_OK')).catch(error => {console.error(error);process.exitCode = 1;});

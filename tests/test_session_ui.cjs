const assert=require('node:assert/strict'),fs=require('node:fs'),vm=require('node:vm');
async function check(){
 const elements=new Map(),calls=[],a='11111111-1111-4111-8111-111111111111',b='22222222-2222-4222-8222-222222222222',c='33333333-3333-4333-8333-333333333333';
 function element(tag='div',cls='',text=''){return {tagName:tag,className:cls,textContent:text,dataset:{},style:{},value:'',checked:false,hidden:false,children:[],listeners:{},scrollTop:0,
  classList:{contains(name){return cls.split(/\s+/).includes(name)},add(){},toggle(){}},append(...nodes){this.children.push(...nodes)},replaceChildren(...nodes){this.children=nodes},
  addEventListener(name,fn){this.listeners[name]=fn},focus(){this.focused=true},setAttribute(name,value){this[name]=value},showModal(){this.open=true},close(){this.open=false},querySelector(selector){return this.children.find(c=>selector==='.'+c.className)}}}
 const $=id=>{if(!elements.has(id))elements.set(id,element());return elements.get(id)};
 const state={$,document:{body:element('body')},node:element,projectId:'project',current:{id:'project',route_id:'project',state:{session_id:a,cli_alive:true},messages:[],jobs:[],activity:{tools:[],tasks:[]}},
   URL,URLSearchParams,location:{href:'http://127.0.0.1:18765/?project=project',origin:'http://127.0.0.1:18765',search:'?project=project'},window:{history:{replaceState(){}}},
   sessionViewVersion:0,busy:false,chatStamp:'',stopRealtime(){},messageModes:new Map(),messageSending:new Set(),setTimeout,labels:{working:'正在处理'},time:x=>x,compact:x=>String(x),
   paintProject:async()=>{},toast:()=>{},request:async(path,payload)=>{calls.push({path,payload});return {}},operation:async(path,payload)=>{calls.push({path,payload});return {}},
   poll:async()=>{const sid=vm.runInContext('selectedSessionId',state);state.current={id:'project',route_id:'runtime',draft:sid===c,state:{session_id:sid,cli_alive:sid!==c},messages:[],jobs:[],activity:{tools:[],tasks:[]}}}};
 vm.createContext(state);vm.runInContext(fs.readFileSync('session-ui.js','utf8'),state);const run=x=>vm.runInContext(x,state);
 run('selectedSessionId='+JSON.stringify(a));
 assert.ok(state.sessionRequest('/api/project?id=project').path.includes('session='+a));
 assert.equal(state.sessionRequest('/api/sync-prepare',{id:'project'}).payload.session,undefined,'Project sync stays project-scoped');
 const text='  中文🙂\n';assert.equal(state.sessionRequest('/api/message',{text}).payload.text,text);
 $('message-input').value='A 的子会话';$('sync-before-send').checked=true;
 state.switchSessionProject('project','another');state.projectId='another';state.current=null;state.restoreSessionDraft();
 assert.equal($('message-input').value,'');assert.equal($('sync-before-send').checked,false);
 $('message-input').value='另一项目';
 state.switchSessionProject('another','project');state.projectId='project';state.restoreSessionDraft();
 assert.equal($('message-input').value,'A 的子会话');assert.equal($('sync-before-send').checked,true);
 assert.equal(state.sessionRequest('/api/message',{text}).payload.session,a);
 $('message-input').value='A 会话草稿';$('follow').checked=false;$('chat').scrollTop=123;state.messageModes.set('project','queue');
 await state.selectSession(b);assert.equal($('message-input').value,'');assert.equal(state.current.state.session_id,b);
 $('message-input').value='B 会话草稿';await state.selectSession(a);assert.equal($('message-input').value,'A 会话草稿');assert.equal($('chat').scrollTop,123);
 assert.equal(state.messageModes.get('project'),'queue');assert.equal(calls.length,0,'Viewing a session never activates it or sends a prompt');
 const u={id:'native:0',native_uuid:'native',kind:'user',text:'same'},live={id:'native',kind:'user',text:'same'};
 const received={...live,delivery:'queued',cli_confirmed:true};
 const merged=state.combineSessionMessages([{...u,historical:true}],[received]);
 assert.equal(merged.length,1);assert.equal(merged[0].id,live.id);assert.equal(merged[0].cli_confirmed,true);
 assert.equal(merged[0].native_uuid,u.native_uuid,'The live receipt retains the native message action');
 const blocks=[0,1].map(i=>({id:'reply:'+i,native_uuid:'reply',historical:true,kind:'assistant',text:'重复'}));
 const revised={id:'local',native_uuid:'reply',stream_key:'80:1',kind:'assistant',text:'已修订'};
 const update=state.combineSessionMessages(blocks,[...blocks,revised]);
 assert.deepEqual(Array.from(update,row=>row.text),['重复','已修订']);
 const sid=state.current.state.session_id,historyKey=state.sessionKey(sid);
 state.current.history_page={checked_at:1};state.current.messages=[{...u,historical:true},received,{id:'expired'}];
 state.mergeSessionHistory();
 assert.deepEqual(Array.from(run('sessionHistory.get('+JSON.stringify(historyKey)+').messages'),r=>r.id),[u.id]);
 delete state.current.history_page;state.current.messages=[received];state.mergeSessionHistory();
 assert.deepEqual(Array.from(state.current.messages,r=>r.id),[received.id]);
 state.current.activity={tools:[{id:'t',name:'Bash',status:'completed'}],tasks:[],context:{source:'last_response',totalTokens:300,at:'2026-11-09T02:00:00Z'}};
 state.current.context={source:'native',totalTokens:99,maxTokens:1000,at:'2026-11-09T01:00:00Z'};
 assert.equal(state.contextData().totalTokens,300,'A stale manual query cannot replace the latest response usage');
 state.current.context.at='2026-11-09T03:00:00Z';assert.equal(state.contextData().totalTokens,99);
 state.evidence='tools';const body=element();state.renderNativeEvidence(body);assert.equal(body.children.length,1);
 body.replaceChildren();state.resetNativeEvidence();state.renderNativeEvidence(body);assert.equal(body.children.length,1,'Returning from file view rebuilds tools');
 state.current.historical=true;state.renderSessionUI();assert.equal($('send-button').disabled,true);assert.equal($('session-resume').hidden,false);
 state.current.historical=false;state.renderSessionUI();assert.equal($('send-button').disabled,false,'Returning from history allows messages again');
 state.current.state.cli_alive=false;state.current.state.fresh_session=true;state.renderSessionUI();assert.equal($('session-resume').hidden,true,'A fresh session starts with its first message rather than a misleading resume button');state.current.state.cli_alive=true;state.current.state.fresh_session=false;
 state.messageSending.add(state.sessionKey());state.renderSessionUI();assert.equal($('send-button').disabled,true);state.messageSending.clear();
 state.clearSentSessionDraft(state.sessionKey(),'A 会话草稿');assert.equal(run('sessionDrafts.has(sessionKey())'),false,'A sent draft cannot reappear after switching back');
 $('compact-instructions').value='保留接口约定';
 await $('compact-form').listeners.submit({preventDefault(){}});
 assert.equal(calls.at(-1).payload.text,'/compact 保留接口约定');
 const row=element(),author=element('div','author');row.append(author);
 state.decorateNativeMessage(row,{kind:'assistant',native_uuid:a,session_id:b});state.decorateNativeMessage(row,{kind:'assistant',native_uuid:a,session_id:b});
 assert.equal(author.children.length,1,'Output pushes do not duplicate message actions');
 author.children[0].listeners.click();assert.equal(run('sessionForm.messageId'),a);assert.equal(run('sessionForm.identifier'),b);
 // New is a composer action, not a naming dialog or a CLI start.
 $('session-command-dialog').close();let resolveNew;
 state.request=async(path,payload)=>{calls.push({path,payload});return new Promise(resolve=>resolveNew=resolve)};
 const previousCalls=calls.length,creating=state.newSession(),duplicate=state.newSession();
 assert.equal(calls.length,previousCalls+1,'Repeated clicks cannot allocate parallel drafts');
 assert.equal(calls.at(-1).path,'/api/session-new');assert.equal(calls.at(-1).payload.title,undefined);
 resolveNew({session_id:c});await creating;await duplicate;
 assert.equal($('session-command-dialog').open,false);assert.equal(state.current.state.session_id,c);
 state.renderSessionUI();assert.equal($('session-name').textContent,'新会话');assert.equal($('send-button').disabled,false);
 assert.equal($('session-resume').hidden,true);assert.equal($('history-load').disabled,true);
 $('message-input').value='尚未发送的草稿';await state.selectSession(a);
 state.request=async(path,payload)=>{calls.push({path,payload});return {session_id:c}};
 await state.newSession();assert.equal($('message-input').value,'尚未发送的草稿','Returning to the draft preserves unsent input');
 const originalRequest=state.request;
 let resumeReply;
 state.request=()=>new Promise(resolve=>{resumeReply=resolve});
 const resuming=state.resumeSession(a);
 state.projectId='another-project';resumeReply({session_id:a,message:'已恢复'});
 await resuming;
 assert.notEqual(run('selectedSessionId'),a,'Old resume response must not select a session in another project');
 state.projectId='project';state.request=originalRequest;
 const desktop=fs.readFileSync('desktop-ui.js','utf8');
 state.desktopSessionStamp='';vm.runInContext(desktop.slice(desktop.indexOf('function renderDesktopSessions()'),desktop.indexOf('async function loadDesktopSessions(')),state);
 run('sessionRowsProject="project";sessionRows=[{session_id:'+JSON.stringify(a)+',title:"已有会话"}]');
 state.renderDesktopSessions();assert.equal($('desktop-sessions').children.length,1,'An empty current composer is never inserted into history');
 state.current.draft=false;state.current.session_title='首条消息标题';state.renderDesktopSessions();
 assert.equal($('desktop-sessions').children.length,2);assert.equal($('desktop-sessions').children[0].title,'首条消息标题');
 for(const [rename,fork] of [[undefined,undefined],[false,false],[true,false],[false,true],[true,true]]){
  const body=element('body','wevia-node-claude');
  body.dataset.nativeHistory='available';
  if(rename!==undefined)body.dataset.nativeRename=rename?'available':'unavailable';
  if(fork!==undefined)body.dataset.nativeFork=fork?'available':'unavailable';
  const partial={...state,document:{body},current:{...state.current,draft:false,state:{session_id:a,cli_alive:true}}};
  vm.createContext(partial);vm.runInContext(fs.readFileSync('session-ui.js','utf8'),partial);
  vm.runInContext('sessionRows=[{session_id:'+JSON.stringify(a)+',title:"已有会话"}]',partial);
  partial.renderSessionList();partial.renderSessionUI();
  const labels=$('session-list').children[0].children[2].children.map(button=>button.textContent);
  assert.deepEqual(labels,['查看','继续',...(rename?['改名']:[]),...(fork?['分叉']:[])]);
  assert.equal($('history-load').disabled,false);assert.equal($('session-fork').disabled,!fork);
  const message=element(),author=element('div','author');message.append(author);
  partial.decorateNativeMessage(message,{kind:'assistant',native_uuid:a,session_id:b});
  assert.equal(author.children.length,Number(Boolean(fork)));
 }
 console.log('SESSION_UI_ROUTING_DRAFT_HISTORY_CONTEXT_ACTIONS_CHECK_OK');
}
check().catch(e=>{console.error(e);process.exitCode=1});

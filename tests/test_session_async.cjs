'use strict';
const {controls,loadScripts,checkAsync}=require('./frontend.cjs'),assert=require('node:assert/strict');
function fixture(){
 const {$,node:element,document}=controls();
 const requests=[],toasts=[];
 const s={$,document,node:element,projectId:'project-A',current:{id:'project-A',state:{session_id:'session-A',cli_alive:true},messages:[],jobs:[],activity:{tools:[],tasks:[]}},URL,URLSearchParams,location:{href:'http://127.0.0.1:18776/?project=project-A',origin:'http://127.0.0.1:18776',search:''},window:{history:{replaceState(_a,_b,url){s.lastURL=String(url)}}},busy:false,chatStamp:'',stopRealtime(){},messageModes:new Map(),messageSending:new Set(),setTimeout,labels:{},time:x=>x,compact:String,paintProject:async()=>{},toast:m=>toasts.push(m),operation:async()=>{},poll:async()=>{s.current={...s.current,id:s.projectId,state:{session_id:run('selectedSessionId')}}}};
 s.request=(path,payload)=>new Promise((resolve,reject)=>requests.push({path,payload,resolve,reject}));
 const run=loadScripts(s,'session-ui.js');
 return {s,$,requests,toasts,submit:()=>$('session-command-form').dispatchEvent({type:'submit',preventDefault(){}})};
}
async function forks(){
 const normal=fixture();normal.s.openSessionForm('fork','session-A','message-A');normal.$('session-title-input').value='名称';const first=normal.submit(),repeat=normal.submit();assert.equal(normal.requests.length,1);assert.equal(normal.requests[0].payload.id,'project-A');assert.equal(normal.requests[0].payload.message_id,'message-A');normal.requests[0].resolve({session_id:'fork-A'});await Promise.all([first,repeat]);assert.equal(normal.s.current.state.session_id,'fork-A');
 for(const mode of ['switch-project','switch-away-and-back','close-only']){
  const f=fixture();f.s.openSessionForm('fork','session-A');const pending=f.submit();f.$('session-command-dialog').close();
  if(mode!=='close-only'){f.s.projectId='project-B';f.s.switchSessionProject('project-A','project-B');if(mode==='switch-away-and-back'){f.s.projectId='project-A';f.s.switchSessionProject('project-B','project-A')}}
  f.requests[0].resolve({session_id:'fork-A'});await pending;assert.notEqual(f.s.current.state.session_id,'fork-A');
 }
 for(const outcome of ['success','failure']){
  const f=fixture();f.s.openSessionForm('fork','session-A');const one=f.submit();f.$('session-command-dialog').close();f.s.openSessionForm('fork','session-B');assert.equal(f.$('session-command-submit').disabled,false);const two=f.submit();
  if(outcome==='success')f.requests[0].resolve({session_id:'fork-old'});else f.requests[0].reject(new Error('old error'));await one;
  assert.equal(f.$('session-command-dialog').open,true);assert.equal(f.$('session-command-submit').disabled,true);assert.equal(f.$('session-command-message').textContent,'正在处理…');
  f.requests[1].resolve({session_id:'fork-new'});await two;assert.equal(f.s.current.state.session_id,'fork-new');
 }
 const scope=fixture();scope.s.openSessionForm('fork','session-A');scope.s.projectId='project-B';await scope.submit();assert.equal(scope.requests.length,0);
 const rename=fixture();rename.s.openSessionForm('rename','session-A',null,'Name');const renamed=rename.submit();rename.requests[0].resolve({});for(let n=0;n<4;n++)await Promise.resolve();rename.requests[1].resolve({sessions:[]});await renamed;assert.equal(rename.toasts.at(-1),'会话名称已保存');
}
function page(kind,text,next,eof=false,available=true){return kind==='tool'?{name:'Bash',status:'completed',input:{command:'fixture'},output:text,next_offset:next,eof}:{available,text,next_offset:next,eof}}
async function pagination(kind){
 const open=f=>kind==='tool'?f.s.openToolDetails('tool'):f.s.openTaskOutput('task');
 const f=fixture();const initial=open(f);f.requests[0].resolve(page(kind,'A',1));await initial;
 const one=f.$('execution-more').onclick(),two=f.$('execution-more').onclick();assert.equal(f.requests.length,2);f.requests[1].resolve(page(kind,'B',2));await Promise.all([one,two]);assert.equal(f.$('execution-output').textContent,'AB');
 const failed=f.$('execution-more').onclick();assert(f.requests[2].path.endsWith('offset=2'));f.requests[2].reject(new Error('one retry'));await failed;assert.equal(f.$('execution-more').disabled,false);assert.equal(f.$('execution-output').textContent,'AB');
 const retry=f.$('execution-more').onclick();assert(f.requests[3].path.endsWith('offset=2'));f.requests[3].resolve(page(kind,'C',3,true));await retry;assert.equal(f.$('execution-output').textContent,'ABC');
 if(kind==='task'){const refresh=f.$('execution-more').onclick();assert(f.requests[4].path.endsWith('offset=3'));f.requests[4].resolve(page(kind,'D',4,true));await refresh;assert.equal(f.$('execution-output').textContent,'ABCD')}
 const g=fixture();const first=open(g);g.requests[0].resolve(page(kind,'A',1));await first;const old=g.$('execution-more').onclick();const newer=open(g);assert.equal(g.$('execution-more').disabled,true);g.requests[1].resolve(page(kind,'stale-B',2));await old;assert.equal(g.$('execution-output').textContent,'');assert.equal(g.$('execution-more').disabled,true);g.requests[2].resolve(page(kind,'C',1));await newer;
 const fresh=g.$('execution-more').onclick();assert(g.requests[3].path.endsWith('offset=1'));g.requests[3].resolve(page(kind,'D',2,true));await fresh;assert.equal(g.$('execution-output').textContent,'CD');
 const h=fixture();const broken=open(h);h.requests[0].reject(new Error('first page failed'));await broken;assert.equal(h.$('execution-more').hidden,false);assert.equal(h.$('execution-more').disabled,false);const recovered=h.$('execution-more').onclick();assert(h.requests[1].path.endsWith('offset=0'));h.requests[1].resolve(page(kind,'R',1));await recovered;assert.equal(h.$('execution-output').textContent,'R');
 const closed=h.$('execution-more').onclick();h.$('execution-dialog').close();const toastCount=h.toasts.length;h.requests[2].reject(new Error('late close failure'));await closed;assert.equal(h.toasts.length,toastCount);
 if(kind==='task'){const p=fixture();const waiting=open(p);p.requests[0].resolve(page(kind,'',0,true,false));await waiting;const later=p.$('execution-more').onclick();p.requests[1].resolve(page(kind,'ready',5,true));await later;assert.equal(p.$('execution-output').textContent,'ready')}
}

checkAsync('Fork and rename ignore duplicate submits and replies for a closed or replaced form', forks);
for (const kind of ['tool', 'task']) {
 checkAsync(kind + ' output retries at the original cursor and ignores stale pages', () => pagination(kind));
}

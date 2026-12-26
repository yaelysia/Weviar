'use strict';
const fs=require('node:fs'), vm=require('node:vm'), assert=require('node:assert/strict');
const src=fs.readFileSync('agents.js','utf8');
const context={deviceRows:()=>[{id:'local'}],deviceName:id=>id,agentProviders:()=>[['codex','Codex']],
    agentTarget:id=>({device:id,account:'local',identity:[],caps:[],local:true}),queueMicrotask,clearTimeout,
    setTimeout:callback=>{callback();return 1},LOCAL:'local',page:null};
vm.createContext(context);
const run=body=>vm.runInContext(body,context);
run(src.slice(src.indexOf('function createSessionFeed('),src.indexOf('const agentRecents=')));
const flush=()=>new Promise(resolve=>setImmediate(resolve));
async function test(){
    const calls=[];
    const feed=context.feed=context.createSessionFeed({invoke:async(source,op,options)=>{
        calls.push(options);
        const {query,archived,cursor}=options;
        return {sessions:[{thread_id:[query||'list',archived?'archive':'active',cursor||'first'].join('/'),title:'title'}],
            next_cursor:cursor?null:'second'};
    }},()=>{});
    feed.refresh();await flush();
    feed.search('body');await flush();
    assert.equal(feed.status().more,true);
    feed.setArchived(true);await flush();
    assert.ok(calls.some(row=>row.query==='body'&&row.archived));
    await feed.more();
    for(const scope of ['active','archive'])assert.ok(feed.rows().some(row=>row.id==='body/'+scope+'/second'));
    feed.refresh(true);await flush();
    assert.ok(feed.rows().some(row=>row.id==='body/archive/second'));
    feed.setArchived(false);await flush();
    assert.ok(!feed.rows().some(row=>row.archived));
    feed.search('');feed.setArchived(true);await flush();await feed.more();
    assert.ok(feed.rows().some(row=>row.id==='list/archive/second'));

    let deliver,complete=false;
    const delayed=context.createSessionFeed({invoke:async(source,op,{cursor})=>{
        if(cursor)return new Promise(done=>{deliver=done});
        return {sessions:[{thread_id:'first'}],next_cursor:complete?null:'next'};
    }},()=>{});
    delayed.refresh();await flush();
    const more=delayed.more();
    delayed.refresh(true);await flush();
    deliver({sessions:[{thread_id:'tail'}],next_cursor:null});
    await more;
    assert.ok(delayed.rows().some(row=>row.id==='tail'));
    complete=true;delayed.refresh(true);await flush();
    assert.deepEqual(Array.from(delayed.rows(),row=>row.id),['first']);
    assert.equal(delayed.status().more,false);

    const project={project_id:'project',directory_id:'dir',working_directory:'/same'};
    let resolve;
    context.projectView={agentDirectories:()=>new Promise(done=>{resolve=done})};
    const loading=feed.loadGroups();
    run(src.slice(src.indexOf('    function bindingOf('),src.indexOf('    function choosePlace(')));
    Object.assign(context,{agentRecents:{find(){}},conversation:(target,provider)=>({target,provider}),
        controls(){},drawNew(){},scheduleModels(){},inspectGit(){},tools:{choices(){}},note(){}});
    run(src.slice(src.indexOf('    function choosePlace('),src.indexOf('    function places(')));
    const registered={device:'local',path:'/same',project_id:'project',directory_id:'dir'};
    assert.equal(context.bindingOf(registered),null);
    const cold=context.choosePlace(registered,null);
    assert.equal(cold.bindingPending,true);
    assert.equal(cold.projectId,'project');
    assert.equal(cold.directoryId,'dir');
    resolve([{name:'项目',directories:[{deviceId:'local',target:{},project}]}]);await loading;
    await flush();
    assert.equal(cold.binding.project,project);
    assert.equal(cold.bindingPending,false);
    assert.equal(context.bindingOf(registered).project,project);
    assert.equal(context.bindingOf({device:'local',path:'/same'}),null);
    assert.equal(context.bindingOf({...registered,directory_id:'revoked'}),null);
}
test().catch(error=>{console.error(error);process.exitCode=1});

// Switch away, then reopen the same composer before the old write returns.
// A newer draft may exist in another tab or alongside the pending attempt.
function checkLateReceipt({next='',external=null}){
    const storage=new Map();
    const element=()=>({value:'',dataset:{},setAttribute(){},replaceChildren(){},querySelector(){},append(){},focus(){}});
    const prompt=element(), controls={prompt,items:element(),files:element()};
    const composer=()=>({target:{device:'local'},dir:'/repo',owner:['local','me'],provider:'codex',files:[]});
    const ctx=vm.createContext({page:composer(),ui:name=>controls[name],setInterval:()=>0,clearInterval(){},make:element,
        create:element,badge:element,layoutPage(){},drawOptions(){},note(){},toEnd(){},tools:{files(){},close(){}},
        localStorage:{getItem:key=>storage.get(key)??null,setItem:(key,value)=>storage.set(key,value),removeItem:key=>storage.delete(key)}});
    const part=(a,b)=>src.slice(src.indexOf(a),src.indexOf(b,src.indexOf(a)));
    vm.runInContext(part("    const DRAFTS=","    const reading=")+part("    function beginSend","    function historyRows"),ctx);
    const key=vm.runInContext('draftKey(page)',ctx), name='weviar.sessions.drafts/'+key;
    prompt.value='已受理';
    const send=ctx.beginSend(ctx.page,prompt.value);
    prompt.value=next;
    ctx.stashRecovery(ctx.page);ctx.remember();
    if(external!==null)storage.set(name,JSON.stringify({text:external,at:1}));
    ctx.page=composer();
    prompt.value=ctx.readDraft(key);
    ctx.restoreRecovery(ctx.page);
    send.acceptAway();
    assert.equal(ctx.page.otherDraft,undefined);
    assert.equal(prompt.value,external??next);
    assert.equal(ctx.readDraft(key),external??next);
}
checkLateReceipt({});
checkLateReceipt({next:'另一条'});
checkLateReceipt({external:'另一窗口的草稿'});
checkLateReceipt({external:'已受理'});

// Git's NUL-delimited status keeps raw names. Diff headers quote special
// characters, and deleted file contents can look like another header.
{
    const tools=fs.readFileSync('agent-tools.js','utf8');
    const changes=vm.runInNewContext('('+tools.slice(tools.indexOf('function changes(status, text)'),tools.indexOf('function diffTab(p)')).trim()+')');
    const diff='diff --git "a/name\\twith\\nline" "b/name\\twith\\nline"\n--- "a/name\\twith\\nline"\n+++ "b/name\\twith\\nline"\n@@ -1 +1 @@\n-old\n+new\n'+
        'diff --git a/gone b/gone\n--- a/gone\n+++ /dev/null\n@@ -1 +0,0 @@\n--- a/ghost\n'+
        'diff --git a/old "b/space \\\"dst\\\""\nrename from old\nrename to "space \\\"dst\\\""\n';
    const files=changes([' M name\twith\nline',' D gone','R  space "dst"'],diff);
    assert.deepEqual(Array.from(files,file=>[file.name,file.plus,file.minus]),[
        ['name\twith\nline',1,1],['gone',0,1],['space "dst"',0,0]
    ]);
}

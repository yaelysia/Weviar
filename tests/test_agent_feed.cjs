'use strict';
const fs=require('node:fs'), vm=require('node:vm'), assert=require('node:assert/strict');
const {checkAsync,loadScripts}=require('./frontend.cjs');
const src=fs.readFileSync('agents.js','utf8');
const part=(a,b)=>src.slice(src.indexOf(a),src.indexOf(b,src.indexOf(a)));
const context={deviceRows:()=>[{id:'local'}],deviceName:id=>id,WeviarUI:{prefs:{load:()=>[]}},
    agentTarget:id=>({device:id,account:'local',identity:[],caps:['agent.codex.history.v1'],local:true}),queueMicrotask,clearTimeout,
    setTimeout:callback=>{callback();return 1},LOCAL:'local',page:null};
const run=loadScripts(context,'agents.js');
const flush=()=>new Promise(resolve=>setImmediate(resolve));
checkAsync('同文引导只在对应轮次和输入到达时对齐，上一段流式回答不重复显示',async()=>{
    const guide={turn:'t',request:'request2',count:3,text:'问题',itemId:'question'};
    const user={role:'user',text:'同文'};
    const seen=messages=>context.codexGuideRecorded(guide,[{id:'old',messages:[user,user,user]},{id:'t',messages}]);
    assert.equal(seen([user,user]),false);
    assert.equal(seen([user,user,user]),true);
    assert.equal(seen([user,{...user,input_id:'request2'}]),true);
    const visible=(text,id,recent=[])=>context.codexStreamText({partial:text,partial_id:id},recent,guide);
    assert.equal(visible('问题','question'),'');
    assert.equal(visible('问题','new'),'问题');
    assert.equal(visible('后续','next',[{message:{role:'assistant',text:'后续',item_id:'next'}}]),'');
    assert.equal(visible('后续',null,[{message:{role:'assistant',text:'后续'}}]),'');
});
checkAsync('会话增量只接受对应版本，支持顺序变化、删除和局部更新',async()=>{
    const base={revision:'v1',data:{turns:[{id:'gone'},{id:'last'}]}};
    const delta={base:'v1',revision:'v2',field:'turns',data:{turns:[1,{id:'new'}]}};
    const patch=packet=>context.applySessionPage(base,packet);
    assert.deepEqual(patch(delta).data.turns,[base.data.turns[1],{id:'new'}]);
    assert.equal(patch({...delta,base:'older'}),null);
    assert.equal(patch({...delta,data:{turns:[2]}}),null);
    assert.equal(patch({revision:'v1',base:'v1',at:1}).data,base.data);
    assert.deepEqual(patch({...delta,data:{turns:[]}}).data.turns,[]);
});
checkAsync('会话分页、连接代次和项目绑定保留各自的读取结果',async()=>{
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

    // 切换连接后可以看旧列表，旧请求的失败和下一页游标都不能进入新连接。
    let reject, connection='old';
    const target=context.agentTarget;
    context.agentTarget=id=>({...target(id),connection,caps:['agent.codex.history.v1','agent.codex.owned.v1']});
    const tasks=[];
    context.nodeManagement={readTasks:()=>new Promise(done=>tasks.push(done))};
    const changed=context.createSessionFeed({invoke:async(s,op,{cursor})=>cursor?
        new Promise((_,fail)=>{reject=fail}):{sessions:[{thread_id:'base'}],next_cursor:'second'}},()=>{});
    changed.refresh();tasks.shift()({});await flush();
    const pending=changed.more();
    connection='new';changed.sync();
    reject(Error('old'));await pending;
    assert.equal(changed.rows()[0].id,'base');
    assert.equal(changed.status().more,false);
    assert.equal(changed.status().failed.length,0);
    changed.refreshActive();changed.refresh(true);
    const jobs=id=>({jobs:[{id,title:id}]});
    tasks.pop()(jobs('new'));await flush();
    tasks.pop()(jobs('old'));await flush();
    assert.equal(changed.rows().find(row=>row.task).task.id,'new');
    context.agentTarget=target;

    const project={project_id:'project',directory_id:'dir',working_directory:'/same'};
    let resolve;
    context.projectView={agentDirectories:()=>new Promise(done=>{resolve=done})};
    const loading=feed.loadGroups();
    Object.assign(context,{conversation:(target,provider)=>({target,provider}),
        controls(){},drawNew(){},scheduleModels(){},inspectGit(){},tools:{choices(){}},note(){}});
    run(part('    function bindingOf(','    function places('));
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
});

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

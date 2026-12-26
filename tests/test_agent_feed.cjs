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

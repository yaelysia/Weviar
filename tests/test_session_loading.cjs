'use strict';
const {pageTest}=require('./browser.cjs');
async function audit({id,section,shown,check,tick,wait,nav,agentItem:item,panelEvents,panelApi,httpError}){
    const q=section('agents'), until=wait(240,20);
    const caps=['agent.codex.owned.v1','agent.codex.delegate','agent.codex.history.v1','terminal.background.v1','agent.panel.v1'];
    const panel={local:{name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'me',capabilities:caps},csrf:'fixture',peers:[],directory:[],storage_devices:[]};
    const threads=['Waiting','Broken','One','Two'].map((name,i)=>({thread_id:name,title:name,workspace:'/tmp',updated_at:Date.now()/1000-i}));
    let release, progress=0;
    const broken=[],counts={};
    panelEvents();
    panelApi(async p=>{
        if(!p)return panel;
        const a=p.arguments||{}, op=p.id||p.operation||p.action;
        if (op==='agent.codex.sessions')return {sessions:threads,owner_account:'me'};
        if (op==='codex-task-list')return {jobs:[{codex_session_id:'Waiting',id:'codex_wait',title:'Waiting',phase:'running',cwd:'/tmp'}]};
        if (op==='codex-task-progress'){progress++;return {id:'codex_wait',phase:'running',codex_session_id:'Waiting',cwd:'/tmp',progress:{tools:[],partial:'progress'}}}
        if (op==='agent.codex.history'){
            let which=a.thread_id;counts[which]=(counts[which]||0)+1;
            if (which==='Waiting')await new Promise(r=>release=r);
            if (which==='Broken'){broken.push(a.limit);return httpError(400,'原生历史响应过大，请减小每页条数')}
            return {owner_account:'me',thread:{...threads.find(x=>x.thread_id===which),status:'idle'},turns:[{id:'t1',status:'completed',messages:[{role:'assistant',text:which+' body'}]}]};
        }
        if(op==='project-list')return {devices:[],projects:[]};
        if(op==='agent.codex.models')return {models:[]};
        return {};
    });
    await until(()=>shown(id('home-view')),'home');nav('agents');await until(()=>item('Waiting')&&item('One'),'rows');
    item('Waiting').click();await until(()=>release,'pending');
    await until(()=>progress>0,'历史未返回，任务进度也被阻塞');
    check(!q('items').innerText,'unexpected visible text');
    release();
    item('Broken').click();await tick(2400);
    check(broken.length===1&&broken.every(v=>v===5),'failed attempts='+broken.join(','));
    check(!q('items').innerText,'broken item unexpected');
    item('One').click();await until(()=>q('items').textContent.includes('One body'),'One');
    item('Two').click();await until(()=>q('items').textContent.includes('Two body'),'Two');
    const now=Date.now;Date.now=()=>now()+16000;
    item('One').click();check(q('items').textContent.includes('One body'),'切回时等待网络才显示已读正文');
    Date.now=now;await until(()=>counts.One===2,'未重新校验');
    check(counts.One===2,'恢复时重复读取了正文');
}

async function running({id,section,shown,check,tick,wait,nav,agentItem:item,panelEvents,panelApi,httpError}){
    const q=section('agents'),until=wait(300,20);
    const caps=['agent.codex.owned.v1','agent.codex.delegate','agent.codex.history.v1','terminal.background.v1','agent.panel.v1'];
    const panel={local:{name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'me',capabilities:caps},csrf:'fixture',peers:[],directory:[],storage_devices:[]};
    const thread={thread_id:'T',title:'Active',workspace:'/tmp',updated_at:Date.now()/1000};
    caps.push('agent.session.sync.v1');
    let progress=0,history=0,confirm;
    panelEvents();panelApi(async p=>{
        if(!p)return panel;
        const op=p.id||p.operation||p.action;
        const page=(revision,data)=>({revision,at:Date.now()-20000,data:{owner_account:'me',...data}});
        if(op==='agent.codex.sessions')return page('list',{sessions:[thread]});
        if(op==='codex-task-list')return {jobs:[{codex_session_id:'T',id:'codex_wait',title:'Active',phase:'running',cwd:'/tmp'}]};
        if(op==='codex-task-progress'){
            if(!progress)await new Promise(resolve=>confirm=resolve);
            progress++;
            return {id:'codex_wait',phase:'running',codex_session_id:'T',cwd:'/tmp',progress:{tools:[],partial:'progress'},live_input:{thread_id:'T',turn_id:'turn',queued:[]}}}
        if(op==='agent.codex.history'){
            if(p.cached)return page('old',{thread,turns:[{id:'old',messages:[{role:'assistant',text:'preview'}]}]});
            if(++history===1)return httpError(400,'history request failed');
            return page('now',{thread,turns:[{id:'t1',messages:[{role:'assistant',text:'earlier text'}]}]});
        }
        if(op==='project-list')return {devices:[],projects:[]};
        if(op==='agent.codex.models')return {models:[]};
        return {};
    });
    await until(()=>shown(id('home-view')),'home');nav('agents');await until(()=>item('Active'),'rows');
    item('Active').click();
    await until(()=>confirm && q('items').textContent.includes('preview'),'进度核对前的只读预览');
    check(q('stop').disabled && q('send').disabled,'快照允许对未核实的任务操作');
    confirm();
    await until(()=>progress>=2,'progress');
    check(history===1 && q('items').textContent.includes('preview'),'失败后未保留原文');
    q('prompt').value='补充说明';q('prompt').dispatchEvent(new Event('input'));
    check(!q('stop').disabled && !q('send').disabled && !q('steer').disabled,'已验证的运行任务仍被历史错误阻塞');
    check(q('history-text').textContent.includes('history request failed'),'error still visible: '+q('status').textContent);
    check(!q('reload').disabled,'reload disabled');
    q('reload').click();await until(()=>q('items').textContent.includes('earlier text'),'重读未恢复正文');
    check(history===2 && !q('history-text').textContent,'history attempts '+history+', progress attempts '+progress);
}
async function cc({id,section,shown,check,tick,wait,nav,agentItem:item,panelEvents,panelApi,httpError}){
    const q=section('agents'),until=wait(300,20);
    const panel={local:{name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'me',capabilities:['agent.claude-code.console','agent.claude.panel.v1']},csrf:'fixture',peers:[],directory:[],storage_devices:[]};
    let reads=0,release;
    panelEvents();panelApi(async p=>{
        if(!p)return panel;
        if(p.id==='agent.claude.projects')return {projects:[{id:'p',workspace:'/x'},{id:'q',workspace:'/y'}],owner_account:'me'};
        if(p.id==='agent.claude.sessions'){
            reads++;
            if(p.arguments.id==='p')return httpError(400,'directory unavailable');
            await new Promise(done=>release=done);
            return {sessions:[],warning:'history stale',owner_account:'me'};
        }
        if(p.action==='project-list')return {devices:[],projects:[]};return {};
    });
    await until(()=>shown(id('home-view')),'home');nav('agents');await until(()=>release,'queries');
    await until(()=>q('retries').textContent.includes('directory unavailable'),'单个目录错误必须立即可见');
    release();await tick(100);
    check(q('notice').textContent.includes('没有读到')&&q('notice').title.includes('directory unavailable')&&q('retries').textContent.includes('history stale'),'notice '+q('notice').textContent);
}

async function deep({id,section,shown,check,tick,wait,nav,agentItem:item,panelEvents,panelApi,httpError}){
    const q=section('agents'),until=wait(300,20);
    const panel={local:{name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'me',capabilities:['agent.claude-code.console','agent.claude.panel.v1']},csrf:'fixture',peers:[],directory:[],storage_devices:[]};
    let reads=0;
    panelEvents();panelApi(async p=>{
        if(!p)return panel;
        if(p.id==='agent.claude.projects')return {projects:[{id:'p',workspace:'/x'}],owner_account:'me'};
        if(p.id==='agent.claude.sessions'){reads++;return httpError(400,'project temporarily unavailable')}
        if(p.action==='project-list')return {devices:[],projects:[]};return {};
    });
    await until(()=>shown(id('home-view')),'home');location.hash='#/sessions/local/claude/tid';
    await until(()=>reads && !q('retry-open').hidden,'目录错误没有重试入口');
    check(location.hash.endsWith('/tid'),'错误清除了原会话链接');
}
async function noProvider({id,section,shown,check,tick,wait,panelEvents,panelApi}){
    const q=section('agents'),until=wait(300,20);
    const panel={local:{name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'me',capabilities:[]},csrf:'fixture',peers:[],directory:[],storage_devices:[]};
    let n=0;panelEvents();panelApi(async p=>{if(!p)return panel;if(p.id==='agent.claude.projects')n++;return {}});
    await until(()=>shown(id('home-view')),'home');location.hash='#/sessions/local/claude/tid';
    await until(()=>!q('retry-open').hidden,'设备未提供能力，页面一直停在打开中');check(n===0 && !q('opening').hidden && location.hash.endsWith('/tid'),'result '+n+' '+q('opening').hidden+' '+location.hash);
}

async function snapshot({id,section,shown,check,wait,nav,agentItem:item,panelEvents,panelApi}){
    const q=section('agents'), until=wait(300,20);
    const caps=['agent.codex.history.v1','agent.codex.delegate','terminal.background.v1','agent.panel.v1','agent.session.sync.v1'];
    const local={name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'me',capabilities:caps};
    const thread={thread_id:'thread',title:'Snapshot',workspace:'/workspace',updated_at:123456};
    const old={id:'first',messages:[{role:'user',text:'cached body'}]};
    let complete, releaseList, base;
    const push=panelEvents();
    panelApi(async p=>{
        if(!p)return {local,csrf:'fixture',peers:[],directory:[],storage_devices:[]};
        const at=Date.now()-20000;
        if(p.id==='agent.codex.sessions'){
            if(p.cached)return {at,revision:'list',data:{owner_account:'me',sessions:[thread]}};
            await new Promise(r=>releaseList=r);
            return {at,base:p.base,revision:'list'};
        }
        if(p.id==='agent.codex.history'){
            if(p.cached)return {at,revision:'v1',data:{owner_account:'me',thread,turns:[old]}};
            base=p.base;
            await new Promise(r=>complete=r);
            return {at,base,revision:'v2',field:'turns',data:{owner_account:'me',thread,turns:[0,
                {id:'next',messages:[{role:'assistant',text:'fresh answer'}]}]}};
        }
        if(p.action==='session-cache')return {enabled:true};
        if(p.action==='project-list')return {devices:[],projects:[]};
        if(p.id==='agent.codex.models')return {models:[]};
        return {};
    });
    await until(()=>shown(id('home-view')),'home');nav('agents');
    await until(()=>releaseList && item('Snapshot'),'列表仍在同步时快照没有显示');
    item('Snapshot').click();
    await until(()=>complete && q('items').textContent.includes('cached body'),'正文快照');
    check(q('send').disabled && q('history-text').textContent.includes('记录'),'未标注快照或已允许续接');
    check(base==='v1','同步请求没有携带恢复的版本');
    releaseList();complete();
    await until(()=>q('items').textContent.includes('fresh answer') && !q('send').disabled,'增量未合并');
    check(q('items').textContent.split('cached body').length===2 && !q('history-text').textContent,'快照重复或同步标记残留');
    push('snapshot',{local:{...local,session_scope:'other-profile'},csrf:'fixture',peers:[],directory:[],storage_devices:[]});
    await until(()=>!shown(q('items')) || !q('items').textContent.includes('cached body'),'切换账户后旧快照仍然可见');
}

async function liveBeforeLog({id,section,shown,check,wait,nav,agentItem:item,panelEvents,panelApi}){
    const q=section('agents'), until=wait(300,20);
    const local={name:'Desk',platform:'linux',running:true,ssh_account:'me',
        capabilities:['agent.claude-code.console','agent.claude.panel.v1']};
    let release, cursor;
    panelEvents();
    panelApi(async p=>{
        if(!p)return {local,csrf:'fixture',peers:[],directory:[],storage_devices:[]};
        const reply=data=>({owner_account:'me',...data});
        if(p.id==='agent.claude.projects')return reply({projects:[{id:'p',workspace:'/x'}]});
        if(p.id==='agent.claude.sessions')return reply({sessions:[{session_id:'s',route_id:'r',title:'Approval',phase:'working'}]});
        if(p.id==='agent.claude.messages'){
            await new Promise(r=>release=r);
            return reply({messages:[{role:'user',text:'Question'}],source:'log',after:7});
        }
        if(p.id==='agent.claude.live'){
            cursor=p.arguments.after;
            return reply({session_id:'s',phase:'waiting_input',tools:[],pending:[{id:'req',name:'Read',details:'{}'}]});
        }
        if(p.action==='project-list')return {devices:[],projects:[]};
        return {};
    });
    await until(()=>shown(id('home-view')),'home');nav('agents');
    await until(()=>item('Approval'),'row');item('Approval').click();
    await until(()=>release && q('questions').textContent.includes('Claude Code 想'),'审批被慢历史阻塞');
    check(cursor==null,'尚未收到正文时从头拉取日志');
    release();
    await until(()=>q('items').textContent.includes('Question'),'正文迟到后没有显示');
    check(q('questions').textContent.includes('Claude Code 想'),'迟到的历史覆盖了审批');
}

for(const narrow of [false,true]){
    for(const [name,scenario] of [
        ['加载历史与任务进度并行、超限停止重试、切回原位显示',audit],
        ['加载失败后任务进度保留错误，重新读取可恢复',running],
        ['加载时及时报告各个目录的错误与警告',cc],
        ['加载 Claude 历史时独立显示审批',liveBeforeLog],
        ['链接在目录失败后保留原地址和重试入口',deep],
        ['链接在未提供能力时可重试',noProvider],
        ['快照在后台更新前显示，并用原版本接收正文增量',snapshot],
    ])pageTest('会话'+name+(narrow?'（手机）':'（桌面）'),scenario,{narrow,budget:15000});
}

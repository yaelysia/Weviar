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

async function steerDuringTurn({id,section,shown,check,wait,nav,tick,agentItem:item,panelEvents,panelApi}){
    const q=section('agents'),until=wait(500,20);
    const capabilities=['agent.codex.owned.v1','agent.codex.delegate','agent.codex.history.v1','terminal.background.v1','agent.panel.v1'];
    const thread={thread_id:'native',title:'Steer',workspace:'/work',updated_at:12345};
    const job={id:'codex_example',phase:'running',codex_session_id:'native',cwd:'/work',
        live_input:{thread_id:'native',turn_id:'turn',queued:[]}};
    const first={role:'user',text:'原始问题'};
    const answer={role:'assistant',text:'尚未入库的提问',item_id:'ask'};
    const later={role:'assistant',text:'引导后的回答',item_id:'answer'};
    let request,lag=true,readAfterSteer=0;
    panelEvents();
    panelApi(async p=>{
        if(!p)return {local:{name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'me',capabilities},
            csrf:'fixture',peers:[],directory:[],storage_devices:[]};
        if(p.id==='agent.codex.sessions')return {owner_account:'me',sessions:[thread]};
        if(p.operation==='codex-task-list')return {jobs:[job]};
        if(p.operation==='codex-task-progress'){
            const current=request?later:answer;
            return {...job,progress:{partial:current.text,partial_id:current.item_id}};
        }
        if(p.operation==='codex-task-input'){
            check(p.params.mode==='steer' && !request,'引导重复发送或错误排队');
            request=p.params.request_id;
            return {request_id:request,state:'steered'};
        }
        if(p.id==='agent.codex.history'){
            if(request)readAfterSteer++;
            const messages=lag?[first]:[first,{role:'assistant',text:'第一段说明',item_id:'note'},answer,
                {role:'user',text:'用户补充',input_id:request},later];
            return {thread,owner_account:'me',turns:[{id:'turn',status:'inProgress',messages}]};
        }
        if(p.action==='project-list')return {devices:[],projects:[]};
        return {};
    });
    await until(()=>shown(id('home-view')),'home');nav('agents');
    await until(()=>item('Steer'),'row');item('Steer').click();
    await until(()=>q('items').textContent.includes(first.text) && q('partial').textContent.includes(answer.text),'原问题与实时提问');
    q('prompt').value='用户补充';q('prompt').dispatchEvent(new Event('input'));q('steer').click();
    await until(()=>readAfterSteer && q('partial').textContent.includes(later.text),'同一轮引导后立即核对正文并继续跟随进度');
    const body=()=>q('items').textContent+q('partial').textContent;
    const ordered=words=>words.every((word,i)=>body().split(word).length===2 &&
        (!i || body().indexOf(words[i-1]) < body().indexOf(word)));
    check(ordered([first.text,answer.text,'用户补充',later.text]),'原生记录滞后时折叠或重复了回答：'+body());
    lag=false;
    await until(()=>body().includes('第一段说明'),'运行中同一轮没有再次读取原生正文');
    await tick(1400);
    check(ordered([first.text,'第一段说明',answer.text,'用户补充',later.text]),'原生记录对齐后消息有重复、丢失或错序：'+body());
    check(!q('partial').textContent && !body().includes('引导已提交'),'正式记录没有替换临时回显');
}

async function predictions({id,section,shown,wait,nav,agentItem:item,check,tick,panelApi,panelEvents}){
    const q=section('agents'), until=wait(300,20);
    const capabilities=['agent.claude-code.console','agent.claude.panel.v1','agent.codex.owned.v1','agent.codex.history.v1',
        'agent.codex.delegate','agent.panel.v1','agent.codex.prediction.v1','terminal.background.v1'];
    const local={name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'demo',capabilities};
    const thread={thread_id:'T',workspace:'/demo',title:'Predict Codex',updated_at:Date.now()/1000};
    let reads=0, sends=0, active=true, ccTurn='c1', queued=0;
    panelEvents();
    panelApi(async p=>{
        if(!p)return {local,csrf:'fixture',peers:[],directory:[],storage_devices:[]};
        const reply=data=>({owner_account:'demo',...data});
        if(p.id==='agent.claude.projects')return reply({projects:[{id:'p',workspace:'/demo'}]});
        if(p.id==='agent.claude.sessions')return reply({sessions:[{session_id:'s',title:'Predict CC',phase:'working',route_id:'r'}]});
        if(p.id==='agent.claude.messages')return reply({session_id:'s',source:'src',after:5,messages:[{role:'assistant',text:'done'}]});
        if(p.id==='agent.claude.live')return reply({session_id:'s',phase:active?'working':'idle',queued,pending:[],tools:[],
            suggestion:{turn_id:ccTurn,text:'继续验证 CC'},tail:{source:'src',after:5,messages:[]}});
        if(p.id==='agent.codex.sessions')return reply({sessions:[thread]});
        if(p.id==='agent.codex.history'){
            reads++;
            return reply({thread:{...thread,status:'idle'},turns:[{id:'t',status:'completed',messages:[{role:'assistant',text:'done'}]}],
                prediction_pending:reads===1,suggestion:{turn_id:reads===1?'previous':'t',text:'继续验证 Codex'}});
        }
        if(p.operation==='codex-task-list')return {jobs:[]};
        if(p.id==='agent.codex.submit'||p.id==='agent.claude.send'||p.operation==='codex-task-input')sends++;
        if(p.action==='project-list')return {devices:[],projects:[]};
        return {};
    });
    await until(()=>shown(id('home-view')),'home');nav('agents');
    await until(()=>item('Predict Codex') && item('Predict CC'),'rows');
    const field=q('prompt'), hint=q('suggestion');
    const key=(key,extra={})=>field.dispatchEvent(new KeyboardEvent('keydown',{key,bubbles:true,cancelable:true,...extra}));
    item('Predict Codex').click();
    await until(()=>q('items').textContent.includes('done'),'Codex answer');
    check(!shown(hint) && !field.value,'过期建议不应出现');
    await until(()=>shown(hint) && hint.textContent.includes('继续验证 Codex'),'建议迟于正文到达');
    check(!field.value && !q('items').textContent.includes('继续验证'),'建议误入草稿或历史');
    key('Tab',{isComposing:true});key('Tab',{shiftKey:true});
    check(!field.value,'输入法或反向切换焦点误采纳建议');
    key('Tab');
    check(field.value==='继续验证 Codex' && !shown(hint) && !sends,'Tab 应只填入');
    item('Predict CC').click();
    await until(()=>q('items').textContent.includes('done') && !field.value,'切换 CC');
    check(!shown(hint),'工作中不应显示建议');
    field.value='我的内容';field.dispatchEvent(new Event('input'));active=false;
    await tick(1300);
    check(!shown(hint) && field.value==='我的内容','迟到的预测覆盖了自己的内容');
    field.value='';field.dispatchEvent(new Event('input'));
    await until(()=>shown(hint) && hint.textContent.includes('继续验证 CC'),'CC 空闲建议');
    key('Escape');
    check(!shown(hint) && !field.value,'忽略建议不应改写草稿');
    ccTurn='c2';
    await until(()=>shown(hint),'新一轮可以再提示');
    hint.click();
    check(field.value==='继续验证 CC' && !sends && !shown(hint),'点击只填入，不自动提交');
}

async function questions({id,section,shown,wait,nav,agentItem:item,press,check,panelApi,panelEvents}){
    const q=section('agents'),until=wait(280,20),caps=['agent.claude-code.console','agent.claude.panel.v1','agent.codex.owned.v1','agent.codex.history.v1','agent.codex.delegate','agent.panel.v1','terminal.background.v1'];
    const local={name:'Desk',version:'1',platform:'linux',running:true,capabilities:caps,ssh_account:'demo'};
    const question={id:'not-the-key',question:'需要哪项？',options:[{label:'甲'},{label:'乙'}],multiSelect:true};
    const ask={name:'AskUserQuestion',id:'r1',details:JSON.stringify({questions:[question]})};
    let pending=[ask],response,answer,skip,queries=0;
    const thread={thread_id:'T',workspace:'/demo',title:'Codex case',updated_at:Date.now()/1000};
    const job={id:'codex_example',codex_session_id:'T',cwd:'/demo',phase:'waiting_input',pending:[{id:'req',questions:[{id:'choice',question:'选哪一项？',options:[{label:'A'},{label:'B'}]}]}]};
    panelEvents();panelApi(async p=>{
        if(!p)return {local,csrf:'fixture',peers:[],directory:[],storage_devices:[]};
        const reply=data=>({owner_account:'demo',...data});
        if(p.id==='agent.claude.projects')return reply({projects:[{id:'p',workspace:'/demo'}]});
        if(p.id==='agent.claude.sessions')return reply({sessions:[{session_id:'s',title:'CC case',phase:'waiting_input',route_id:'r'}]});
        if(p.id==='agent.claude.messages')return reply({session_id:'s',source:'src',after:5,messages:[{role:'user',text:'go'}]});
        if(p.id==='agent.claude.live')return reply({session_id:'s',phase:pending.length?'waiting_input':'working',generation:'worker',pending,tools:[],tail:{source:'src',after:5,messages:[]}});
        if(p.id==='agent.claude.respond'){check(p.arguments.expected_generation==='worker','回答未绑定 CC 进程');response=p.arguments.response;pending=[];return reply({ok:true})}
        if(p.id==='agent.codex.sessions')return reply({sessions:[thread]});
        if(p.id==='agent.codex.history')return reply({thread,turns:[{id:'t',messages:[{role:'user',text:'go'},{role:'assistant',text:'普通问句？',questions:[{title:'旧题'}]}]}]});
        if(p.operation==='codex-task-list')return {jobs:[job]};
        if(p.operation==='codex-task-progress')return job;
        if(p.operation==='codex-task-respond'){skip=p.params;job.pending=[];job.phase='running';return {accepted:true}}
        if(p.operation==='codex-task-input'){
            check(!answer,'重复引导');
            answer=p.params;
            return {state:'unknown'};
        }
        if(p.operation==='codex-task-input-status'){
            queries++;
            job.live_input.prompts=[];
            return {state:'steered',request_id:p.params.request_id};
        }
        if(p.action==='project-list')return {devices:[],projects:[]};
        return {};
    });
    await until(()=>shown(id('home-view')),'home');nav('agents');await until(()=>item('CC case')&&item('Codex case'),'rows');
    item('CC case').click();const panel=q('questions');
    await until(()=>panel.textContent.includes('需要哪项'),'ask');
    press(panel,'甲');check(panel.querySelector('[aria-checked=true]'),'selected');
    pending=[ask,{id:'r2',name:'Read',details:'{}'}];
    await until(()=>panel.querySelectorAll('section').length===2,'two cards');
    check(panel.querySelector('[aria-checked=true]'),'新审批清空了另一题的选择');
    press(panel,'乙');press(panel,'其他');
    const input=panel.querySelector('input');input.value='补充';input.dispatchEvent(new Event('input'));press(panel,'回答');
    await until(()=>response && !panel.textContent,'submit');
    check(response.updatedInput.answers['需要哪项？']==='甲, 乙, 补充','multi-select payload '+JSON.stringify(response));

    item('Codex case').click();await until(()=>panel.textContent.includes('选哪一项'),'codex');
    check(!panel.textContent.includes('其他') && panel.textContent.includes('跳过'),'默认不允许自填，应可跳过');
    check(!panel.textContent.includes('旧题'),'历史记录不应有操作');
    job.live_input={thread_id:'T',turn_id:'t',queued:[],prompts:[{id:'async',questions:[{title:'先做哪一步？',options:['检查','验证']},{title:'理由？',options:[]}]}]};
    q('prompt').value='未发出的草稿';q('prompt').dispatchEvent(new Event('input'));
    await until(()=>panel.textContent.includes('先做哪一步'),'异步题和阻塞请求并存');
    const guide=panel.querySelector('[data-guide]');
    check(guide.disabled && !shown(q('steer')),'阻塞时不能引导');
    press(panel,'验证');
    const free=panel.querySelectorAll('input')[2];
    free.value='先跑小样本';free.dispatchEvent(new Event('input'));
    const fold=guide.closest('details');
    fold.querySelector('summary').click();
    check(!fold.open && free.value==='先跑小样本','收起时不应清空回答');
    fold.querySelector('summary').click();
    press(panel,'跳过');
    await until(()=>skip && !guide.disabled && shown(q('steer')),'跳过后应恢复引导');
    check(skip.answers===null && skip.request_id==='req' && free.isConnected && free.value==='先跑小样本','跳过后异步题草稿丢失');
    guide.click();
    await until(()=>queries && !panel.textContent,'引导结果不明应查原回执');
    check(queries===1 && answer.mode==='answer' && answer.question_id==='async' && answer.turn_id==='t' && answer.thread_id==='T' &&
          JSON.stringify(answer.answers)==='["验证","先跑小样本"]','错误的异步回答 '+JSON.stringify(answer));
    check(q('prompt').value==='未发出的草稿','回答不能清空普通草稿');
    check(q('items').textContent.includes('先跑小样本'),'等待原生历史时也应能看到刚才的回答');
}

for(const narrow of [false,true]){
    for(const [name,scenario] of [
        ['加载历史与任务进度并行、超限停止重试、切回原位显示',audit],
        ['加载失败后任务进度保留错误，重新读取可恢复',running],
        ['加载时及时报告各个目录的错误与警告',cc],
        ['加载 Claude 历史时独立显示审批',liveBeforeLog],
        ['提问保持选择和草稿，区分原生跳过与异步回答',questions],
        ['下一句建议只在当前会话空闲时出现，采纳只填入',predictions],
        ['同一轮立即引导保留中间答复并核对迟到的原生消息',steerDuringTurn],
        ['链接在目录失败后保留原地址和重试入口',deep],
        ['链接在未提供能力时可重试',noProvider],
        ['快照在后台更新前显示，并用原版本接收正文增量',snapshot],
    ])pageTest('会话'+name+(narrow?'（手机）':'（桌面）'),scenario,{narrow,budget:15000});
}

'use strict';

// Store only a digest and a request number. Reconnection changes the transport
// token but not the identity of an uncertain submission.
async function agentReceipt(owner, intent) {
    const data = new TextEncoder().encode(JSON.stringify([owner,intent]));
    const digest = Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',data))).join('.');
    const key = 'weviar.codex.' + digest;
    const old = sessionStorage.getItem(key);
    if (old && /^[a-f0-9]{24}$/.test(old)) return {key,id:old};
    const id = crypto.randomUUID().replaceAll('-','').slice(0,24);
    sessionStorage.setItem(key, id);
    return {key,id};
}
function codexPermissions(mode) {
    return ['auto_review','user'].includes(mode) ? {write:true,approvals_reviewer:mode} : {write:false};
}
function clearAgentReceipt(receipt) {
    if (sessionStorage.getItem(receipt.key) === receipt.id)
        sessionStorage.removeItem(receipt.key);
}

// Provider adaptation lives here. The page only deals with catalog rows,
// messages and cursors. Writes never enter the read cache.
function agentSessionClient(request) {
    const cache=agentReadCache();
    function invoke(p,op,params={},force=false) {
        const {device,connection,local}=p.target;
        const provider=p.provider;
        const args={device,connection,owner_account:p.account,...params};
        const load=async()=>{
            const result=await request({action:'agent-'+provider,id:'agent.'+provider+'.'+op,arguments:args});
            const owner=result.task || result;
            if ((owner.owner_account && p.account && p.account!==owner.owner_account) ||
                (!local && result.device && result.device!==device))
                throw Error('设备或执行账户已变化，请重新选择设备。');
            return result;
        };
        if (['limits','live','tool'].includes(op)) return load();
        if (!['projects','sessions','history','messages','state','models','options'].includes(op)) {
            cache.clear();
            return load().finally(cache.clear);
        }
        return cache.read(JSON.stringify([p.owner,provider,op,{...args,refresh:undefined}]),load,
            op==='state'?2000:op==='models'?120000:15000,force);
    }
    // One read per execution account and provider, regardless of directory count.
    function projectList(p,force,render) {
        const binding=p.binding, projectId=binding.project.project_id;
        const groups=new Map(), unavailable=new Set(), rows=[];
        const query=p.query.toLowerCase();
        for(const d of binding.directories){
            if(!groups.has(d.deviceId))groups.set(d.deviceId,[]);
            if(d.target)groups.get(d.deviceId).push(d);
        }
        const reads=[];
        for(const [device,dirs] of groups){
            const target=agentTarget(device);
            const providers=agentProviders(target);
            const label=dirs[0]?.label||target.name||device;
            if(!dirs.length || !providers.length || !target.caps.includes('project.agent.mcp.v1')){
                unavailable.add(label);
                continue;
            }
            for(const [provider,name] of providers){
                const active=device===p.target.device && provider===p.provider;
                if(p.managed && !active)continue;
                reads.push(async()=>{
                    try {
                        projectView.checkedRoot(dirs[0]);
                        const result=await projectHistory(target,projectId,provider,force===true || (force==='active' && active));
                        projectView.checkedRoot(dirs[0]);
                        for(const session of result.sessions){
                            const root=dirs.find(d=>d.project.directory_id===session.main_directory && d.project.working_directory===session.path);
                            const id=provider==='claude'?session.id:session.native_session_id;
                            if(!root || !id || (p.waiting && !['waiting_input','waiting','attention'].includes(session.phase)))continue;
                            if(query && ![session.label,id,session.id,session.path,label,name].some(v=>v?.toLowerCase().includes(query)))continue;
                            const date=session.updated_at||session.created_at;
                            const time=typeof date==='number'?(date<1e12?date*1000:date):Date.parse(date)||0;
                            rows.push({id,session,root,provider,name,label,time,active});
                        }
                    } catch { unavailable.add(label+' · '+name); }
                });
            }
        }
        let pending=reads.length;
        let scheduled=false;
        function update(){
            if(scheduled)return;
            scheduled=true;
            queueMicrotask(()=>{
                scheduled=false;
                rows.sort((a,b)=>b.time-a.time||a.label.localeCompare(b.label)||a.id.localeCompare(b.id));
                render(rows,pending,[...unavailable]);
            });
        }
        if(!pending)update();
        for(const read of reads)read().finally(()=>{pending--;update();});
    }
    async function list(p,cursor,force) {
        if (!p.cc) return invoke(p,'sessions',{query:p.query,archived:p.archived,cursor},force);
        const project=p.project;
        if (!project) return {sessions:[],owner_account:p.account,warning:'填写执行目录即可新建 Claude Code 会话。'};
        const result=await invoke(p,'sessions',{id:project.id,refresh:force},force);
        const query=p.query.toLowerCase();
        const sessions=result.sessions.filter(row=>
            !row.project_bound && (!p.managed || row.route_id) && (!p.waiting || ['waiting_input','waiting','attention'].includes(row.phase)) &&
            [row.title,row.session_id,row.summary,row.first_prompt].some(
                text=>typeof text==='string' && text.toLowerCase().includes(query))
        ).map(row=>({thread_id:row.session_id,title:row.title,workspace:project.workspace,
            updated_at:row.last_modified/1000,managed:!!row.route_id,phase:row.phase}));
        return {...result,sessions};
    }
    async function history(p,thread,cursor,force) {
        if (!p.cc) return invoke(p,'history',{thread_id:thread.thread_id,cursor,limit:5},force);
        const ref={id:p.project.id,session:thread.thread_id};
        let result=await invoke(p,'messages',{...ref,...cursor},force);
        // Managed sessions can have queued input before a transcript exists.
        if (!cursor && thread.managed && !result.messages.length)
            result=await invoke(p,'state',ref,force);
        if (result.session_id && result.session_id!==ref.session) throw Error('Claude Code 会话已变化。');
        const next_cursor=result.before>0 ? {before:result.before,source:result.source} : null;
        return {thread,owner_account:result.owner_account,next_cursor,reset:result.reset,
            tail:result.source && Number.isSafeInteger(result.after)?{source:result.source,after:result.after}:null,
            turns:[{messages:result.messages}]};
    }
    async function sendClaude(p,workspace,text,current,settings,files,delivery) {
        let id=p.project?.id;
        let opened;
        if (!p.thread && p.binding) {
            const project=p.binding.project;
            const receipt=await agentReceipt([p.owner,'claude',project],text);
            if (!current()) return;
            const result=await request({action:'node-manage',endpoint:p.target.device,connection:p.target.connection,
                operation:'project-claude-open',params:{project,session:'',request_id:receipt.id}});
            if (!result.id || !result.session) throw Error('没有收到项目会话编号，请更新执行节点。');
            id=result.id;
            opened={session_id:result.session};
            clearAgentReceipt(receipt);
        } else if (!id || p.project.workspace!==workspace) {
            const project=await invoke(p,'register_project',{workspace});
            if (!project.id) throw Error('没有收到目录编号。');
            id=project.id;
        }
        if (!current()) return;
        const thread=p.thread;
        opened ??= thread?.managed ? {session_id:thread.thread_id} : thread
            ? await invoke(p,'resume',{id,session:thread.thread_id}) : await invoke(p,'create',{id});
        if (!opened.session_id || (thread && opened.session_id!==thread.thread_id))
            throw Error('Claude Code 返回的会话与选择不一致。');
        if (!current()) return;
        const ref={id,session:opened.session_id};
        if (Object.keys(settings).length) {
            const applied=await invoke(p,'configure',{...ref,...settings});
            if (!applied.ok) throw Error('执行端未确认会话设置');
            if (!current()) return;
        }
        p.unconfirmed=ref;
        const result=await invoke(p,files.length?'attach':'send',{...ref,text,message_mode:delivery,
            ...(files.length?{files}:{})});
        if (result.session_id!==ref.session || !result.id) throw Error('未收到匹配的发送回执。');
        p.unconfirmed=null;
        return ref;
    }
    function manage(p,operation,params) {
        return request({action:'node-manage',endpoint:p.target.device,connection:p.target.connection,operation,params});
    }
    async function task(p,id,force) {
        const data=p.panel ? await manage(p,'codex-task-progress',{id}) :
            await nodeManagement.readTasks({id:p.target.device,connection:p.target.connection},id,force);
        if (data.id!==id) throw Error('任务编号不匹配');
        return data;
    }
    return {invoke,list,projectList,history,sendClaude,manage,task,clear:cache.clear};
}

function agentProviders(target){
    if(!target.local && !target.connection)return [];
    const result=[];
    if(target.caps.includes('agent.codex.history.v1'))result.push(['codex','Codex']);
    if(target.caps.includes('agent.claude-code.console'))result.push(['claude','Claude Code']);
    return result;
}

function createAgentPage(request, openTasks, changeDevice) {
    const ui = name => document.getElementById('agents-' + name);
    const narrow=()=>window.matchMedia('(max-width:780px)').matches;
    const fold=closed=>{
        ui('view').classList.toggle('folded',closed);
        ui('rail').setAttribute('aria-expanded',String(!closed));
    };
    for (const [id,icon] of [['rail','sidebar'],['refresh','refresh'],['reload','refresh']])
        ui(id).append(consoleIcon(icon));
    ui('rail').onclick=()=>fold(!ui('view').classList.contains('folded'));
    ui('device').onchange=()=>changeDevice(ui('device').value);
    try {ui('shortcut').value=localStorage.getItem('weviar.agent.enter')==='enter'?'enter':'ctrl';} catch{}
    ui('shortcut').onchange=()=>{try{localStorage.setItem('weviar.agent.enter',ui('shortcut').value);}catch{}};
    ui('prompt').onkeydown=e=>{
        if(e.isComposing || e.keyCode===229)return;
        if((e.ctrlKey||e.metaKey)&&['ArrowUp','ArrowDown'].includes(e.key)){
            const history=[...ui('items').querySelectorAll('.agent-user')].reverse();
            if(!history.length)return;
            e.preventDefault();
            if(!page.historyIndex)page.unsent=e.target.value;
            page.historyIndex=Math.max(0,Math.min(history.length,(page.historyIndex||0)+(e.key==='ArrowUp'?1:-1)));
            e.target.value=page.historyIndex?history[page.historyIndex-1].textContent:page.unsent;
            return;
        }
        if((e.key==='/'||e.key==='@')&&!e.target.value&&!e.ctrlKey&&!e.metaKey){
            const b=ui(e.key==='/'?'commands':'mention');
            if(!b.disabled){e.preventDefault();b.click();}
        }
        if(e.key==='Enter'&&!e.shiftKey&&!e.repeat&&(e.ctrlKey||e.metaKey||ui('shortcut').value==='enter')){
            e.preventDefault();ui('compose').requestSubmit();
        }
    };
    let page, stamp, listSeq = 0, readSeq = 0, modelSeq = 0, submitting = false;
    const drafts = new Map(), preferences=new Map(), selections=new Map(), client=agentSessionClient(request);
    let followTimer,followVersion=0,choiceVersion=0,modelTimer;
    function stopFollowing() { clearTimeout(followTimer); ++followVersion; }
    function follow(p,ref,sent=false) {
        stopFollowing();
        const version=followVersion;
        const current=()=>version===followVersion && page===p && p.project?.id===ref.id && p.thread?.thread_id===ref.session;
        let changed=sent, retries=0;
        async function tick() {
            if (!current()) return;
            if (document.hidden || p.reading || submitting) {followTimer=setTimeout(tick,document.hidden?1500:100);return;}
            try {
                const cursor=p.tail;
                const result=await client.invoke(p,p.enhanced?'live':'state',
                    p.enhanced?{...ref,after:0,...cursor}:ref,true);
                if (!current() || result.session_id!==ref.session) return;
                retries=0;
                if(p.tail!==cursor || p.reading){followTimer=setTimeout(tick,100);return;}
                const active=['working','queued','starting','stopping','waiting_input','waiting'].includes(result.phase)||!!result.pending?.length;
                if(p.enhanced){
                    const tail=result.tail;
                    if(tail?.source && Number.isSafeInteger(tail.after)){
                        appendClaude(p,tail);
                        p.tail={source:tail.source,after:tail.after,revision:result.revision};
                    }else if(active && !tail && result.tools?.[0]?.id &&
                             result.tools[0].id!==p.live?.tools?.[0]?.id){
                        // Older execution nodes only expose the transient text.
                        await read(false,true);
                        if(!current())return;
                    }
                    extras.render(p,result,active);
                }
                if(active){
                    changed=true;
                    note('status',result.pending?.length?'等待你的答复':result.queued?'消息已排队':'Claude Code 正在处理…');
                    followTimer=setTimeout(tick,result.pending?.length?1000:p.tail?.revision!=null?75:500);
                } else if(changed) {
                    await read(false,true);
                    if(!current())return;
                    if(!ui('status').classList.contains('error'))note('status','Claude Code · '+phaseText(result.phase));
                    list(false,'active');
                }
            } catch(e) {
                if(!current())return;
                note('status',e.message,true);
                if(++retries<=3)followTimer=setTimeout(tick,500*retries);
            }
        }
        followTimer=setTimeout(tick,0);
    }
    function phaseText(phase) {
        return ({queued:'已排队',working:'执行中',starting:'启动中',stopped:'已停止',idle:'空闲',
            waiting:'等待交互',error:'执行异常'})[phase] || phase || '已登记';
    }
    const node = (tag,text,cls='') => {
        const el = document.createElement(tag);
        el.textContent = text;
        el.className = cls;
        return el;
    };
    const markdown=window.markdownit({html:false,breaks:true});
    markdown.renderer.rules.image=(tokens,i)=>markdown.utils.escapeHtml(tokens[i].content || '[图片]');
    markdown.validateLink=url=>/^https?:\/\//i.test(url);
    function reply(text) {
        const body=node('div','','agent-answer');
        body.innerHTML=markdown.render(text);
        for(const a of body.querySelectorAll('a')) { a.target='_blank'; a.rel='noopener noreferrer'; }
        for(const code of body.querySelectorAll('pre>code')){
            const copy=node('button','复制','agent-copy');
            copy.type='button';
            copy.onclick=async()=>{
                try{await navigator.clipboard.writeText(code.textContent);copy.textContent='已复制';}
                catch{copy.textContent='复制失败';}
            };
            code.before(copy);
        }
        return body;
    }
    function note(id,text,error=false) {
        ui(id).textContent = text;
        ui(id).classList.toggle('error',error);
    }
    const extras=agentTools({ui,node,note,reply,client,current:()=>page,showOptions,setWorkspace,scope:()=>choiceVersion,
        refresh:p=>{if(page===p && p.cc)follow(p,{id:p.project.id,session:p.thread.thread_id},true);}});
    const scopes=new Map();
    function scopeKey(p){return JSON.stringify([p.owner,p.provider,p.target.connection]);}
    function workspaceKey(p){
        const b=p.binding?.project;
        return [p.owner,p.provider,b?['mesh',b.project_id,b.directory_id,b.member,b.incarnation,b.working_directory]:
            ['node',p.nodePath||p.project?.workspace||'']];
    }
    function draftKey(p) { return JSON.stringify([...workspaceKey(p),p.thread?.thread_id]); }
    function selectionKey(p) { return JSON.stringify([...workspaceKey(p),p.target.connection]); }
    function restore(p) {
        const saved=scopes.get(scopeKey(p));
        if(saved){
            p.binding=saved.binding;
            p.nodePath=saved.nodePath;
            p.previousNode=saved.previousNode;
            if(p.cc) p.project=p.projects.find(item=>item.workspace===(p.binding?.project.working_directory||p.nodePath));
        }
        select(selections.get(selectionKey(p)) || null,{restore:true});
    }
    function scopeControls(p){
        const bound=!!p.binding;
        const busy=submitting||!!p.loadingProjects||!p.provider;
        ui('scope').hidden=!p.provider;
        ui('search').placeholder=bound?'搜索会话、设备或 Agent':p.cc?'搜索会话名称或编号':'搜索对话内容';
        ui('local').setAttribute('aria-pressed',String(!bound));
        ui('choose').setAttribute('aria-pressed',String(bound));
        ui('local').disabled=ui('choose').disabled=ui('bound').disabled=busy;
        ui('bound').hidden=!bound;
        ui('bound').replaceChildren(node('span',p.binding?.name||''));
        if(!bound && !p.cc && p.nodePath && !p.projects.some(row=>row.workspace===p.nodePath)){
            p.projects.push({workspace:p.nodePath});
            ui('project').append(new Option(p.nodePath,p.nodePath));
        }
        ui('project').hidden=bound||!p.projects.length;
        if(!bound)ui('project').value=p.cc?p.project?.id||'':p.nodePath||'';
        const dirs=p.binding?.directories;
        ui('scope-note').textContent=!p.provider?'':bound?
            (dirs?new Set(dirs.map(d=>d.deviceId)).size+' 个节点 · '+dirs.length+' 个目录 · ':'')+'本次在 '+p.target.name+' 执行':
            '仅使用 '+p.target.name+' 上的工作目录';
    }
    function remember() {
        if (!page || !page.canSend || (!page.ready && !page.thread)) return;
        const key = draftKey(page);
        if (ui('prompt').value || page.files?.length || (!page.thread && ui('dir').value))
            drafts.set(key,{text:ui('prompt').value,dir:ui('dir').value,binding:page.binding,files:page.files||[],model:ui('model').value,effort:ui('effort').value,mode:ui('cc-mode').value});
        else drafts.delete(key);
    }
    function controls() {
        const busy = submitting || !page.ready || page.reading;
        ui('compose').hidden = !page.canSend;
        for (const id of ['dir','prompt','mode','model','effort','write','skip','models','send']) ui(id).disabled = busy;
        ui('send').textContent = submitting ? '提交中…' : page.cc || ui('write').value!=='read_only' ? '发送' : '只读发送';
        ui('device').disabled=submitting;
        ui('mode').hidden = page.cc || !page.thread;
        ui('project').disabled=submitting || !!page.loadingProjects;
        for (const b of ui('providers').children) b.disabled=submitting;
        ui('dir').readOnly = !!page.thread || !!page.binding;
        ui('location').textContent=page.binding?'项目主目录':'节点目录';
        ui('location').title=page.binding?.name || '';
        ui('browse').hidden=!!page.thread;
        ui('browse').disabled=busy;
        ui('browse').textContent=page.binding?'更换主目录':'浏览目录';
        scopeControls(page);
        ui('skip-option').hidden=ui('skip-option').hidden=page.cc || !!page.binding;
        ui('models').disabled = busy || page.loadingModels;
        ui('cc-mode').disabled=ui('delivery').disabled=ui('commands').disabled=busy;
        ui('add').disabled=busy || !(page.cc?page.enhanced:page.panel);
        ui('mention').disabled=busy || !page.panel || !ui('dir').value.trim();
        ui('file').accept=page.cc?'':'image/png,image/webp,image/jpeg';
        ui('reload').disabled = ui('older').disabled = submitting || page.reading;
        ui('reload').hidden = !page.thread;
        ui('new').disabled = submitting || !page.canSend || !!page.loadingProjects;
        ui('receipt').hidden = !page.task;
        ui('receipt').disabled = submitting;
    }
    function resetModels() {
        clearTimeout(modelTimer);
        page.commands=[];
        page.modelChoice=null;
        ui('config').textContent='';
        ui('cc-mode').value='';
        ++modelSeq;
        page.loadingModels=false;
        ui('model').replaceChildren(new Option('默认模型',''));
        ui('effort').hidden=true;
        ui('effort').replaceChildren();
        page.models=[];
    }
    function select(thread,{restore=false,submitted=false}={}) {
        if (!page || (submitting && !restore)) return;
        const sameThread=thread && page.thread?.thread_id===thread.thread_id && !restore;
        if (sameThread && page.binding) thread={...thread,binding:page.binding};
        remember();
        stopFollowing();
        ++choiceVersion;
        page.thread = thread;
        if(!sameThread || !submitted)page.tail=null;
        if(thread?.binding)page.binding=thread.binding;
        page.historyIndex=0;
        if (thread) selections.set(selectionKey(page),thread);
        else selections.delete(selectionKey(page));
        page.task = null;
        page.reading = false;
        page.ready = !thread && !page.loadingProjects;
        page.before = null;
        ++readSeq;
        const draft = drafts.get(draftKey(page));
        page.files=draft?.files||[];extras.reset(page);
        scopes.set(scopeKey(page),{binding:page.binding,nodePath:page.nodePath||page.project?.workspace,previousNode:page.previousNode});
        ui('archive-option').hidden=page.cc||page.managed||!!page.binding;
        if(page.cc)ui('project').hidden=!!page.binding||!page.projects.length;
        ui('subject').textContent = thread ? thread.title || thread.thread_id : '新建对话';
        ui('dir').value = thread ? thread.workspace || '' : page.binding?.project.working_directory || page.nodePath || draft?.dir || page.project?.workspace || page.lastDir || '';
        ui('prompt').value = draft?.text || '';
        ui('skip').checked = false;
        ui('write').value=page.permission || 'auto_review';
        if (!submitted && !sameThread) {
            resetModels();
            page.modelChoice=draft;
            scheduleModels();
        }
        ui('mode').value = 'resume';
        if (!submitted) ui('items').replaceChildren();
        ui('older').hidden = true;
        for (const row of ui('list').children) row.setAttribute('aria-current',String(row.dataset.active!=='false' && row.dataset.id===thread?.thread_id));
        note('status','');
        controls();
        extras.info(page);
        if (thread && submitted && page.cc) {
            page.ready=true;
            controls();
        } else if (thread) {
            read();
            if(page.enhanced && thread.managed && !submitted) follow(page,{id:page.project.id,session:thread.thread_id});
        }
        else {
            const start=node('div','','agent-start');
            start.append(consoleIcon('bot'),node('h3',page.canSend?'开始新对话':'选择一条对话'),
                node('p',page.canSend?'选择项目或工作目录，告诉 '+page.label+' 要做什么。' : '从会话列表中查看历史。'));
            ui('items').append(start);
            describeWorkspace();
        }
    }
    function describeWorkspace(){
        const start=ui('items').querySelector('.agent-start');
        if(!start || !page?.canSend)return;
        const name=page.binding?.name || page.project?.name;
        start.querySelector('h3').textContent=name?'在「'+name+'」中开始对话':'开始新对话';
        start.querySelector('p').textContent=ui('dir').value?
            [page.target.name,page.label,ui('dir').value].join('  ·  '):'选择项目或工作目录，告诉 '+page.label+' 要做什么。';
        ui('subject').textContent=name?name+' · 新建对话':'新建对话';
    }
    function messageNodes(p,m){
        return [node('strong',m.role==='user'?'你':p.label),m.role==='user'?node('p',m.text,'agent-user'):reply(m.text)];
    }
    function appendClaude(p,tail){
        const items=ui('items'), log=ui('log');
        const near=log.scrollHeight-log.scrollTop-log.clientHeight<85;
        if(tail.reset){
            items.replaceChildren();
            p.before=tail.before>0?{before:tail.before,source:tail.source}:null;
            ui('older').hidden=!p.before;
        }
        for(const m of tail.messages){
            items.querySelector(':scope > .quiet')?.remove();
            if(m.role==='user'){
                const pending=items.querySelector('[data-pending-user]');
                if(pending && pending.textContent===m.text){
                    delete pending.dataset.pendingUser;
                    continue;
                }
            }
            items.append(...messageNodes(p,m));
        }
        if(near)log.scrollTop=log.scrollHeight;
    }
    async function read(older=false,force=false) {
        const p=page, thread=p.thread;
        if (!thread || submitting || p.reading) return;
        remember();
        const ticket=++readSeq;
        const cursor=older ? p.before : undefined;
        p.reading=true;
        controls();
        note('status','正在读取对话…');
        try {
            const result=await client.history(p,thread,cursor,force);
            if (page!==p || readSeq!==ticket) return;
            if (result.thread.thread_id!==thread.thread_id || result.owner_account!==p.account ||
                (thread.workspace && result.thread.workspace!==thread.workspace)) throw Error('执行账户或工作目录已变化，请刷新列表。');
            p.thread={...thread,workspace:result.thread.workspace,title:result.thread.title || thread.title};
            selections.set(selectionKey(p),p.thread);
            if(!p.binding)p.lastDir=p.thread.workspace;
            ui('dir').value=p.thread.workspace || '';
            if(!thread.workspace && p.thread.workspace && !p.cc && !p.models.length)scheduleModels();
            extras.info(p);
            ui('subject').textContent=result.thread.title || thread.title || thread.thread_id;
            const log=ui('log'), items=ui('items'), height=log.scrollHeight;
            const rows=[];
            for (const turn of result.turns) for (const m of turn.messages)
                rows.push(...messageNodes(p,m));
            if(p.cc && (!older || result.reset))p.tail=result.tail;
            if (older && !result.reset) items.prepend(...rows);
            else items.replaceChildren(...rows);
            p.before=result.next_cursor;
            ui('older').hidden=!p.before;
            if (!rows.length && !older) items.append(node('p','暂无可显示的消息','quiet'));
            log.scrollTop=older && !result.reset ? log.scrollTop+log.scrollHeight-height : log.scrollHeight;
            if (!older) p.activeTurn=result.turns.at(-1)?.status==='inProgress';
            p.ready=!!p.thread.workspace && !p.activeTurn && result.thread.status!=='active';
            note('status', !p.thread.workspace ? '原会话缺少工作目录，仅供查看。' :
                !p.ready ? '原线程正在执行，暂时只读。' : p.cc && !p.thread.managed ?
                '发送时续接原会话。' : '');
        } catch(e) {
            if (page!==p || readSeq!==ticket) return;
            if (!older) p.ready=false;
            note('status',e.message,true);
        } finally {
            if (page===p && readSeq===ticket) { p.reading=false; controls(); }
        }
    }
    function projectList(p,ticket,force){
        const binding=p.binding;
        const valid=()=>page===p && ticket===listSeq;
        const buttons=new Map();
        client.projectList(p,force,(rows,pending,unavailable)=>{
            if(!valid())return;
            const list=ui('list');
            if(!buttons.size)list.replaceChildren();
            rows.forEach((row,index)=>{
                if(!buttons.has(row)){
                    const {root,provider,session,id,name,label,time,active}=row;
                    const b=node('button','');
                    b.dataset.id=id;
                    b.dataset.active=String(active);
                    b.setAttribute('aria-current',String(active && p.thread?.thread_id===id));
                    b.title=[label,name,session.path,id].join('\n');
                    b.append(node('strong',session.label||id),node('small',[label,name,time?new Date(time).toLocaleDateString():''].filter(Boolean).join(' · ')));
                    b.onclick=()=>{
                        if(!valid() || submitting)return;
                        try {
                            const target=projectView.checkedRoot(root);
                            const selected={...binding,project:root.project};
                            if(active)openProject(target,provider,selected,session,true);
                            else openProjectChat(target,provider,selected,session);
                        } catch(e){note('notice',e.message,true);}
                    };
                    buttons.set(row,b);
                }
                const button=buttons.get(row);
                if(list.children[index]!==button)list.insertBefore(button,list.children[index]||null);
            });
            note('notice',[pending?'正在读取其余会话…':'',unavailable.length?'未读取 '+unavailable.join('、'):'',
                !pending && !rows.length && !unavailable.length?'暂无匹配会话':''].filter(Boolean).join(' · '));
        });
    }
    async function list(more=false,force=false) {
        const p=page;
        if (!p || p.loadingProjects) return;
        if (p.managed && !p.cc) return taskList(p,more,force);
        const ticket=++listSeq;
        if (!more) {
            p.query=ui('search').value.trim();
            p.archived=ui('archived').checked;
            p.cursor=null;
            if (!force) ui('list').replaceChildren();
        }
        ui('more').hidden=true;
        note('notice','正在查询…');
        try {
            if(p.binding)return projectList(p,ticket,force);
            const result=await client.list(p,p.cursor || undefined,!!force);
            if (p!==page || ticket!==listSeq) return;
            if (p.account && p.account!==result.owner_account) throw Error('执行账户已变化，请重新选择设备。');
            p.account=result.owner_account;
            if (!more) ui('list').replaceChildren();
            let lastGroup=ui('list').lastElementChild?.dataset.workspace;
            for (const thread of result.sessions) {
                if (!p.binding && thread.project_bound) continue;
                if (!p.cc && !p.binding && thread.workspace) {
                    if(!p.projects.some(item=>item.workspace===thread.workspace)){
                        p.projects.push({workspace:thread.workspace});
                        ui('project').append(new Option(thread.workspace,thread.workspace));
                        ui('project').hidden=false;
                    }
                    if(p.nodePath && p.nodePath!==thread.workspace)continue;
                }
                if (!p.cc && p.panel && !p.nodePath && thread.workspace && thread.workspace!==lastGroup) {
                    ui('list').append(node('div',thread.workspace,'agent-group'));
                    lastGroup=thread.workspace;
                }
                const b=node('button','');
                b.type='button';
                b.dataset.id=thread.thread_id;
                b.dataset.workspace=thread.workspace||'';
                b.setAttribute('aria-current',String(thread.thread_id===p.thread?.thread_id));
                b.title=[thread.title,thread.workspace,thread.thread_id].join('\n');
                const date=thread.updated_at ? new Date(thread.updated_at*1000).toLocaleDateString() : '';
                b.append(node('strong',thread.title || thread.thread_id),node('small',[date,p.cc && thread.managed ? phaseText(thread.phase) : thread.workspace].filter(Boolean).join(' · ')));
                b.onclick=()=>{
                    if (page!==p || submitting) return;
                    if(narrow())fold(true);
                    if (p.thread?.thread_id!==thread.thread_id || !p.reading) select(thread);
                };
                ui('list').append(b);
            }
            p.cursor=result.next_cursor;
            note('notice',result.warning || (ui('list').childElementCount ? '' : '暂无匹配会话'));
        } catch(e) {
            if (page===p && ticket===listSeq) note('notice',e.message,true);
        } finally {
            if (page===p && ticket===listSeq) ui('more').hidden=!p.cursor;
        }
    }
    ui('compose').onsubmit=async event=>{
        event.preventDefault();
        const p=page;
        if (!p?.ready || !p.canSend || submitting || p.reading || (!ui('prompt').value.trim()&&!p.files.length)) return;
        if (p.cc) { await submitClaude(p); return; }
        const args={workspace:ui('dir').value.trim(),task:ui('prompt').value.trim()?ui('prompt').value:'请查看所附图片。',
            ...codexPermissions(ui('write').value),skip_git_repo_check:ui('skip').checked};
        if (p.binding) {
            args.weviar_project=p.binding.project;
            args.skip_git_repo_check=true;
            delete args.workspace;
        }
        if (p.thread) {
            args.session={thread_id:p.thread.thread_id,action:ui('mode').value};
            // Let the execution account recover an existing project binding.
            if (!args.skip_git_repo_check) delete args.skip_git_repo_check;
        }
        if (ui('model').value) args.model=ui('model').value;
        if (!ui('effort').hidden && ui('effort').value) args.reasoning_effort=ui('effort').value;
        submitting=true;
        controls();
        const key=draftKey(p);
        try {
            if(p.files.length) args.inline_images=await extras.encode(p);
            if(page!==p)return;
            const receipt=await agentReceipt([p.owner,p.thread?.thread_id],args);
            if (page!==p) return;
            p.task='codex_'+receipt.id;
            note('status','正在提交到 '+p.target.name+'…');
            const result=await client.invoke(p,'submit',{...args,request_id:receipt.id});
            if (result.task?.id!==p.task || result.record?.id!==p.task ||
                (p.account && result.task.owner_account!==p.account) ||
                (!p.target.local && result.task.owner_device!==p.target.device))
                throw Error('任务回执与提交编号或执行账户不一致。');
            if (!result.record.submission_warning) clearAgentReceipt(receipt);
            drafts.delete(key);
            if (page!==p) return;
            ui('prompt').value='';
            p.files=[];extras.reset(p);
            p.task=result.task.id;
            note('status',result.record.submission_warning || '已受理 · '+p.task);
            nodeManagement.clearTasks();
            if (!p.thread) ui('items').replaceChildren();
            ui('items').append(node('strong','你'),node('p',args.task,'agent-user'));
            ui('log').scrollTop=ui('log').scrollHeight;
            p.ready=false;
            ui('stop').hidden=false;
            followTask(p,p.task,result.record);
        } catch(e) {
            if (page===p) note('status',e.message+(p.task?' 请先核对原任务，相同内容重试会复用编号。':''),true);
        } finally { submitting=false; if (page) controls(); }
    };
    function setWorkspace(path,binding,session=null) {
        const p=page;
        if(!p||submitting||p.loadingProjects)return;
        remember();
        if(!p.binding && binding)p.previousNode=p.nodePath||p.project?.workspace||'';
        p.ready=false;
        p.thread=null;
        p.binding=binding;
        p.lastDir='';
        p.nodePath=binding?'':path;
        p.managed=p.waiting=false;
        ui('search').value='';
        ui('archived').checked=false;
        ui('recent').setAttribute('aria-pressed','true');
        for(const name of ['tasks','waiting'])ui(name).setAttribute('aria-pressed','false');
        ui('find').hidden=ui('recent').hidden=false;
        if(p.cc){
            p.project=p.projects.find(item=>item.workspace===path && (!session?.nativeProject||item.id===session.nativeProject));
        }
        select(session);
        list();
        if(narrow())fold(true);
    }
    ui('local').onclick=()=>{
        if(page.binding) setWorkspace(page.previousNode||'');
        else ui('project').hidden?ui('browse').click():ui('project').focus();
    };
    ui('dir').oninput=()=>{ resetModels();scheduleModels();extras.clearWorkspace();ui('skip').checked=false;controls(); };
    ui('dir').onchange=()=>{
        if(page && !page.thread && !page.binding){
            const path=ui('dir').value.trim();
            const previous=page.nodePath||page.project?.workspace||'';
            if(path===previous)return;
            ui('dir').value=previous;
            setWorkspace(path);
        }
    };
    const dialog=ui('dialog'), options=ui('options');
    let dialogVersion=0;
    async function showOptions(title,load) {
        const p=page, ticket=++dialogVersion;
        const version=choiceVersion;
        const current=()=>page===p && dialog.open && ticket===dialogVersion && version===choiceVersion;
        ui('dialog-title').textContent=title+' · '+p.target.name;
        options.textContent='读取中…';
        dialog.showModal();
        try {
            const rows=await load(p,current);
            if (current()) options.replaceChildren(...rows);
        } catch(e) { if (current()) options.textContent=e.message; }
    }
    ui('choose').onclick=()=>showOptions('织域项目 · 选择执行主目录',async(p,current)=>{
        const groups=await projectView.agentDirectories(p.target,current);
        if(!groups.length)return ['尚未登记织域项目，请先在项目页添加。'];
        return [node('small','主目录决定执行节点。同节点可用目录加入工作区，其他节点目录通过织域按需访问。'),
            ...groups.map(({name,directories})=>{
                const group=node('section','','scope-group');
                group.append(node('strong',name+' · '+directories.length+' 个目录'));
                for(const d of directories){
                    const b=node('button','');
                    const here=d.deviceId===p.target.device;
                    b.disabled=!d.target;
                    b.setAttribute('aria-current',String(p.binding?.project.project_id===d.project.project_id &&
                        p.binding?.project.directory_id===d.project.directory_id));
                    b.append(node('span',d.label+(d.target?here?' · 当前节点':' · 切换执行节点':' · 不可用')),
                        node('small',d.project.working_directory));
                    b.onclick=()=>{
                        if(!current()||submitting)return;
                        const binding={name,directories,project:d.project};
                        dialog.close();
                        if(here)setWorkspace(d.project.working_directory,binding);
                        else openProjectChat(d.target,p.provider,binding,null);
                    };
                    group.append(b);
                }
                return group;
            })];
    });
    ui('bound').onclick=()=>ui('choose').click();
    ui('browse').onclick=async()=>{
        if(page.binding)return ui('choose').click();
        const p=page, ticket=readSeq;
        const current=()=>page===p && ticket===readSeq && !p.thread && !submitting;
        try {
            await projectView.agentDirectories(p.target,current,path=>{if(current()) setWorkspace(path);});
        } catch(e) { if(current()) note('status',e.message,true); }
    };
    ui('quota').onclick=()=>showOptions((page.cc?'Claude Code':'Codex')+' 限额',async p=>{
        if (!p.cc && !p.target.caps.includes('agent.codex.limits.v1')) return ['请先将执行设备更新到支持限额查询的版本。'];
        const result=await client.invoke(p,'limits');
        if(p.cc){
            result.windows=Object.entries(result.usage||{}).filter(([key,r])=>key!=='extra_usage'&&typeof r.utilization==='number')
                .map(([key,r])=>({name:key==='five_hour'||key==='seven_day'?'Claude Code':key.replaceAll('_',' '),
                    minutes:key==='five_hour'?300:10080,used_percent:r.utilization,resets_at:Date.parse(r.resets_at)/1000}));
            if(!result.windows.length)return ['当前执行账户没有提供订阅限额。'];
        }
        const rows=result.windows.map(w=>{
            const m=w.minutes;
            const period=!m ? (w.slot==='primary'?'主窗口':'次窗口') :
                m%1440===0 ? m/1440+' 天' : m%60===0 ? m/60+' 小时' : m+' 分钟';
            const free=100-w.used_percent;
            const row=node('div',''), bar=node('progress','');
            bar.max=100; bar.value=free;
            row.append(node('strong',w.name+' · '+period+' · 剩余 '+Number(free.toFixed(2))+'%'),bar,
                node('small',w.resets_at ? '重置时间 '+new Date(w.resets_at*1000).toLocaleString() : '未提供重置时间'));
            return row;
        });
        if (result.allowed===false) rows.unshift(node('p','当前账户暂不可使用常规额度。'));
        return rows;
    });
    function scheduleModels() {
        const p=page;
        clearTimeout(modelTimer);
        if(p.enhanced || (!p.cc && p.panel && ui('dir').value.trim()))
            modelTimer=setTimeout(()=>{if(p===page)loadModels(false);},250);
    }
    function updateEffort(selected) {
        const levels=selected?.levels||[];
        ui('effort').hidden=!levels.length;
        ui('effort').replaceChildren(new Option('默认强度',''),...levels.map(level=>new Option(level,level)));
        if(selected?.default_reasoning_level)
            ui('effort').options[0].text='默认 · '+selected.default_reasoning_level;
    }
    async function loadModels(force,attempt=0) {
        const p=page,ticket=++modelSeq;
        clearTimeout(modelTimer);
        p.loadingModels=true;
        note('config','读取模型…');
        controls();
        try {
            const data=p.cc?await client.invoke(p,'options',{id:p.project?.id,
                session:p.thread?.managed?p.thread.thread_id:undefined,refresh:force},force||!!attempt):
                await client.invoke(p,'models',{workspace:ui('dir').value.trim()||undefined},force);
            if (p!==page || ticket!==modelSeq) return;
            if(data.refreshing && attempt<10){
                modelTimer=setTimeout(()=>{if(page===p&&ticket===modelSeq)loadModels(false,attempt+1);},1500);
                return;
            }
            const prev=p.modelChoice||{};
            const model=ui('model').value||prev.model, effort=ui('effort').value||prev.effort;
            p.modelChoice=null;
            p.commands=data.commands||[];
            p.models=(data.models||[]).map(m=>p.cc?
                {slug:m.value,display_name:m.displayName,resolved:m.resolvedModel,
                 levels:m.supportsEffort===false?[]:m.supportedEffortLevels||[]}:
                {...m,levels:(m.supported_reasoning_levels||[]).map(x=>x.effort).filter(Boolean)}).filter(m=>m.slug);
            const modelId=data.model||p.thread?.model;
            const active=p.models.find(m=>m.slug===modelId || (modelId && m.resolved===modelId));
            const current=active?.display_name||modelId;
            ui('model').replaceChildren(new Option(current?'沿用 · '+current:p.thread?'沿用模型':'默认模型',''),
                ...p.models.map(m=>new Option(m.display_name||m.slug,m.slug)));
            if (p.models.some(m=>m.slug===model)) ui('model').value=model;
            p.activeModel=active || p.models.find(m=>m.slug==='default');
            updateEffort(p.models.find(m=>m.slug===model)||p.activeModel);
            if (data.effort && !model) ui('effort').options[0].text='沿用 · '+data.effort;
            if ([...ui('effort').options].some(o=>o.value===effort)) ui('effort').value=effort;
            if(p.cc){
                ui('cc-mode').options[0].text=data.mode?'沿用 · '+data.mode:'沿用原权限';
                if(prev.mode)ui('cc-mode').value=prev.mode;
            }
            ui('models').replaceChildren(p.models.length?consoleIcon('refresh'):'刷新模型');
            ui('models').setAttribute('aria-label','刷新模型目录');
            note('config',data.warning||(!p.models.length?'未获取模型，可刷新重试':''));
            extras.info(p);
        } catch(e) { if (page===p && ticket===modelSeq) note('config',e.message,true); }
        finally { if (page===p && ticket===modelSeq) { p.loadingModels=false; controls(); } }
    }
    ui('models').onclick=()=>loadModels(page.panel||page.enhanced);
    for(const key of ['effort','cc-mode'])ui(key).onchange=()=>extras.info(page);
    ui('model').onchange=()=>{
        updateEffort(page.models.find(m=>m.slug===ui('model').value)||page.activeModel);
        extras.info(page);
    };
    ui('write').onchange=()=>{page.permission=ui('write').value;controls();extras.info(page);};
    ui('reload').onclick=()=>read(false,true);
    ui('older').onclick=()=>read(true);
    ui('new').onclick=()=>{
        if(narrow()) fold(true);
        if (page.managed) library(false);
        select(null);
        ui('prompt').focus();
    };
    function library(managed,waiting=false) {
        if (!page || page.loadingProjects) return;
        page.managed=managed;
        page.waiting=waiting;
        ui('tasks').setAttribute('aria-pressed',String(managed&&!waiting));
        ui('waiting').setAttribute('aria-pressed',String(waiting));
        ui('recent').setAttribute('aria-pressed',String(!managed));
        ui('archive-option').hidden=page.cc || managed || !!page.binding;
        ui('find').hidden=managed && !page.cc;
        list();
    }
    ui('tasks').onclick=()=>library(true);
    ui('waiting').onclick=()=>library(true,true);
    ui('recent').onclick=()=>library(false);
    const taskLabel=phase=>({queued:'排队中',running:'执行中',waiting_input:'等待交互',unknown:'状态待确认',
        complete:'已完成',error:'失败',cancelled:'已取消'})[phase] || phase || '待确认';
    async function taskList(p,more,force) {
        const ticket=++listSeq;
        ui('more').hidden=true;
        if (!more && !force) ui('list').replaceChildren();
        note('notice','正在查询派单…');
        try {
            const data=await nodeManagement.readTasks({id:p.target.device,connection:p.target.connection},null,force,more?p.cursor:0);
            if (p!==page || ticket!==listSeq) return;
            if (!more) ui('list').replaceChildren();
            for (const job of data.jobs) {
                if (p.waiting && !['waiting_input','unknown'].includes(job.phase))continue;
                if(p.binding ? job.project_binding?.id!==p.binding.project.project_id : !!job.project_binding)continue;
                if(!p.binding && p.nodePath && (job.cwd||job.workspace)!==p.nodePath)continue;
                const b=node('button','');
                b.title=job.id;
                b.dataset.id=job.id;
                b.append(node('strong',job.title || job.task || job.cwd || job.workspace || job.id),
                    node('small',taskLabel(job.phase)+' · '+job.id.slice(-12)));
                b.onclick=()=>{
                    if (p!==page || submitting) return;
                    if (!p.provider) return openTasks(p.target.device,job.id);
                    const root=p.binding?.directories.find(d=>d.target && d.deviceId===p.target.device &&
                        d.project.directory_id===job.project_binding.main_directory &&
                        d.project.working_directory===(job.project_binding.path||job.cwd||job.workspace));
                    if(p.binding && !root)return note('notice','派单原目录已变化，请重新选择项目。',true);
                    if (narrow()) fold(true);
                    remember();
                    ++readSeq;++choiceVersion;
                    if(root)p.binding={...p.binding,project:root.project};
                    p.files=[];extras.reset(p);
                    ui('dir').value=job.cwd||job.workspace||'';
                    p.task=job.id;
                    p.reading=p.ready=false;
                    p.thread=null;
                    ui('older').hidden=true;
                    ui('items').replaceChildren();
                    ui('subject').textContent=job.title || job.cwd || job.workspace || '派单详情';
                    ui('prompt').value='';
                    controls();
                    note('status','正在读取任务…');
                    followTask(p,job.id);
                };
                ui('list').append(b);
            }
            p.cursor=data.next_cursor;
            ui('more').hidden=p.cursor==null;
            note('notice',ui('list').childElementCount?'':p.waiting?'当前页没有待处理任务':'此账户暂无派单');
        } catch(e) { if(p===page && ticket===listSeq) note('notice',e.message,true); }
    }
    function followTask(p,id,initial) {
        stopFollowing();
        const version=followVersion;
        const current=()=>version===followVersion && p===page && p.task===id;
        async function tick(first=false) {
            if (!current()) return;
            if (document.hidden || submitting) { followTimer=setTimeout(()=>tick(first),1000);return; }
            try {
                const task=first && initial?.phase==='complete' && initial.codex_session_id ? initial :
                    await client.task(p,id,!first);
                if (!current()) return;
                if(p.panel)extras.render(p,{...task.progress,pending:task.pending,cancel_requested:task.cancel_requested},['running','queued','waiting_input'].includes(task.phase));
                if (task.phase==='complete' && task.codex_session_id && !ui('prompt').value) {
                    if (initial) client.clear();
                    select({thread_id:task.codex_session_id,binding:p.binding,workspace:p.binding?.project.working_directory||task.cwd||task.workspace||ui('dir').value},{submitted:!!initial});
                    if (task.progress){
                        p.task=id;
                        extras.render(p,task.progress,false);
                        controls();
                    }
                    // Worker content[0] is the machine-readable receipt. Show the reply
                    // immediately while the native transcript loads over the network.
                    const answer=task.result?.content?.[1];
                    if (answer?.type==='text' && answer.text && !task.result.isError) {
                        ui('items').append(node('strong','Codex'),reply(answer.text));
                        ui('log').scrollTop=ui('log').scrollHeight;
                    }
                    if (initial) list(false,'active');
                    return;
                }
                const output=task.result?.content?.map(m=>m.text).filter(Boolean).join('\n\n') || task.error;
                if (output) ui('items').replaceChildren(node('strong','Codex'),reply(output));
                note('status',taskLabel(task.phase)+(task.phase==='waiting_input'&&!p.panel?' · 打开原任务处理交互':'')+' · '+id);
                if (['running','queued','waiting_input'].includes(task.phase))
                    followTimer=setTimeout(tick,p.panel&&task.phase==='running'?1100:3000);
            } catch(e) { if(current()) note('status',e.message+' 请核对原任务。',true); }
        }
        // Let the submit handler restore controls before selecting a completed thread.
        Promise.resolve().then(()=>tick(true));
    }
    function showReceipt() {
        const p=page, task=p.task, selection=readSeq;
        const current=()=>page===p && task===p.task && readSeq===selection && !ui('prompt').value;
        openTasks(p.target.device,task,record=>{
            if (!current() || submitting) return;
            client.clear();
            list();
            select({thread_id:record.codex_session_id});
        });
    }
    ui('receipt').onclick=showReceipt;
    ui('find').onsubmit=e=>{ e.preventDefault(); list(); };
    ui('archived').onchange=()=>list();
    ui('refresh').onclick=async()=>{
        const p=page;
        if(!p || submitting || p.loadingProjects)return;
        if(p.binding && !p.managed){
            const ref=p.binding.project, ticket=++listSeq;
            const current=()=>page===p && ticket===listSeq;
            note('notice','正在刷新项目…');
            try {
                const groups=await projectView.agentDirectories(p.target,current,null,true);
                if(!current())return;
                const group=groups.find(g=>g.directories.some(d=>d.project.project_id===ref.project_id));
                const main=group?.directories.find(d=>d.deviceId===p.target.device && d.target &&
                    d.project.directory_id===ref.directory_id && d.project.working_directory===ref.working_directory &&
                    d.project.member===ref.member && d.project.incarnation===ref.incarnation);
                if(!main)throw Error('原主目录已变化，请重新选择项目。');
                p.binding={...group,project:main.project};
                scopeControls(p);
            } catch(e){if(current())note('notice',e.message,true);return;}
        }
        return p.cc ? loadProjects(p,true) : list(false,true);
    };
    ui('more').onclick=()=>list(true);
    ui('project').onchange=()=>{
        const value=ui('project').value;
        const path=page.cc?page.projects.find(item=>item.id===value)?.workspace:value;
        setWorkspace(path||'');
    };
    async function submitClaude(p) {
        const text=ui('prompt').value, workspace=ui('dir').value.trim();
        if (!workspace) return note('status','请填写执行目录。',true);
        if (p.unconfirmed && !await window.WeviarUI.confirm({
            title:'上一次发送结果未确认',description:'请先在 Claude Code 协作台核对会话 '+p.unconfirmed.session,
            impact:'再次发送可能重复执行。',confirmLabel:'确认再次发送'})) return;
        if (p!==page || submitting) return;
        submitting=true;
        stopFollowing();
        const key=draftKey(p);
        controls();
        note('status','正在发送至 '+p.target.name+'…');
        try {
            const settings={};
            if(p.enhanced){
                if(ui('model').value)settings.model=ui('model').value;
                if(!ui('effort').hidden && ui('effort').value)settings.effort=ui('effort').value;
                if(ui('cc-mode').value)settings.mode=ui('cc-mode').value;
            }
            const files=await extras.encode(p);
            if(page!==p)return;
            const ref=await client.sendClaude(p,workspace,text,()=>page===p,settings,files,ui('delivery').value);
            if (!ref || page!==p) return;
            drafts.delete(key);
            ui('prompt').value='';
            p.files=[];
            if (ref.id!==p.project?.id) {
                p.project={id:ref.id,workspace,name:workspace};
                p.projects.push(p.project);
                ui('project').append(new Option(workspace,ref.id));
                ui('project').hidden=!!p.binding;
                ui('project').value=ref.id;
            }
            submitting=false;
            select({thread_id:ref.session,workspace,managed:true,binding:p.binding,title:p.thread?.title || text.slice(0,80)},{submitted:true});
            ui('items').querySelector('.agent-start')?.remove();
            const pending=node('p',text||'附件','agent-user');
            pending.dataset.pendingUser='1';
            ui('items').append(node('strong','你'),pending);
            ui('log').scrollTop=ui('log').scrollHeight;
            ui('cc-mode').value='';
            scheduleModels();
            list(false,'active');
            follow(p,ref,true);
        } catch (e) {
            if (page===p) note('status', e.message+(p.unconfirmed?' 请核对原会话 '+p.unconfirmed.session+'，不会自动重发。':''),true);
        } finally { submitting=false; if(page) controls(); }
    }
    async function loadProjects(p,force=false) {
        if (p.loadingProjects || submitting && force) return;
        ++listSeq;
        p.loadingProjects=true;
        controls();
        note('notice','正在读取 Claude Code 目录…');
        try {
            const result=await client.invoke(p,'projects',{},force);
            if (page!==p) return;
            p.account=result.owner_account;
            p.projects=result.projects;
            if (p.pendingOpen) {
                const open=p.pendingOpen;
                p.pendingOpen=null;
                p.loadingProjects=false;
                fillProjectOptions(p);
                return openProject(...open);
            }
            if(force && p.binding){
                fillProjectOptions(p);
                ui('project').hidden=true;
                p.loadingProjects=false;
                if(p.thread && !p.projects.some(row=>row.id===p.project?.id && row.workspace===p.project.workspace))
                    return note('notice','原生会话目录已变化，请重新选择。',true);
                return list(false,true);
            }
            const preferred=p.project?.id || preferences.get(p.key)?.project || result.selected;
            const project=p.projects.find(row=>row.id===preferred) || p.projects[0];
            fillProjectOptions(p);
            ui('project').hidden=!project;
            if (project) ui('project').value=project.id;
            p.loadingProjects=false;
            if (!force || p.project?.id!==project?.id || p.project?.workspace!==project?.workspace) {
                remember();
                p.ready=false;
                p.thread=null;
                p.project=project;
                preferences.set(p.key,{provider:p.provider,project:project?.id});
                restore(p);
            }
            list(false,force);
        } catch (e) {
            if (page===p) note('notice',e.message,true);
        } finally { p.loadingProjects=false; if(page===p) controls(); }
    }
    function fillProjectOptions(p) {
        ui('project').replaceChildren(...p.projects.map(row=>{
            const item=new Option(row.name || row.workspace,row.id);
            item.title=row.workspace;
            return item;
        }));
    }
    function openProject(target,provider,binding,session,inList=false){
        const p=page;
        if (!p || submitting || p.provider!==provider || p.target.device!==target.id ||
            (!p.target.local && p.target.connection!==target.connection)) {
            note('notice','执行设备或 Agent 已变化，未打开项目。',true);
            return;
        }
        if (p.loadingProjects) {p.pendingOpen=[target,provider,binding,session];return;}
        const workspace=binding.project.working_directory;
        if (session){
            if (p.cc){
                const project=p.projects.find(x=>x.id===session.native_project_id&&x.workspace===workspace);
                if(!project)return note('notice','找不到原 Claude Code 会话目录，请刷新。',true);
            }
            const thread={thread_id:p.cc?session.id:session.native_session_id,workspace,title:session.label,managed:true,binding};
            if(inList){
                if(p.cc)p.project=p.projects.find(x=>x.id===session.native_project_id);
                select(thread);
            }else setWorkspace(workspace,binding,{...thread,nativeProject:session.native_project_id});
        } else {
            setWorkspace(workspace,binding);
        }
        if(narrow())fold(true);
    }
    function hide() {
        if (!page) return;
        if (dialog.open) dialog.close();
        ++choiceVersion;++modelSeq;clearTimeout(modelTimer);extras.closePanel();
        remember();
        stopFollowing();
        page=null;stamp=null;
        ui('items').replaceChildren();
        ui('list').replaceChildren();
        ui('project').replaceChildren();
        ui('device').disabled=false;
        ui('prompt').value=ui('dir').value=ui('subject').textContent='';
    }
    document.addEventListener('wevia-connections-invalidated',e=>{
        selections.clear();scopes.clear();
        if (page && e.detail.has(page.target.device)) hide();
        else if(page?.binding?.directories.some(d=>e.detail.has(d.deviceId))){
            const p=page;
            ++listSeq;
            queueMicrotask(()=>{if(page===p && p.binding && !p.managed)list();});
        }
    });
    function show(target,claude,preferred,openingProject) {
        const owner=[target.device,target.account,...target.identity];
        const key=JSON.stringify(owner);
        const caps=target.caps;
        const reachable=target.local || !!target.connection;
        const providers=agentProviders(target);
        const choice=preferred || preferences.get(key)?.provider;
        const [provider,label]=providers.find(([id])=>id===choice) || providers[0] || [];
        const next=JSON.stringify([owner,target.connection,providers,provider,caps.includes('agent.panel.v1'),caps.includes('agent.claude.panel.v1'),caps.includes('agent.codex.delegate'),caps.includes('agent.codex.limits.v1'),
            caps.includes('terminal.background.v1'),caps.includes('agent.codex.owned.v1'),caps.includes('agent.claude-code.history')]);
        ui('title').textContent=target.name || 'Agent';
        if (claude) claude.textContent='打开协作台';
        ui('claude').replaceChildren(...(claude && provider==='claude'?[claude]:[]));
        if (stamp===next) return;
        hide();
        stamp=next;
        const cc=provider==='claude';
        const enhanced=cc&&caps.includes('agent.claude.panel.v1'), panel=caps.includes('agent.panel.v1');
        ui('quota').hidden=!provider;
        ui('waiting').hidden=!provider;
        ui('waiting').setAttribute('aria-pressed','false');
        const canSend=cc || !!provider && caps.includes('agent.codex.delegate') && caps.includes('terminal.background.v1');
        page={target,key,owner,provider,label,cc,canSend,panel,enhanced,files:[],account:target.account || undefined,projects:[]};
        if (provider) preferences.set(key,{...preferences.get(key),provider});
        ui('providers').replaceChildren(...providers.map(([id,name])=>{
            const b=node('button',name);
            b.setAttribute('aria-pressed',String(id===provider));
            b.onclick=()=>{if(!submitting && page?.target===target) show(target,claude,id);};
            return b;
        }));
        ui('context').textContent=[label,target.account,cc && !caps.includes('agent.claude-code.history')?
            '可用受管会话，外部历史需 SDK':''].filter(Boolean).join(' · ');
        ui('tasks').hidden=!reachable || !cc && !caps.includes('agent.codex.owned.v1');
        ui('tasks').textContent=cc?'受管会话':'派单';
        ui('recent').setAttribute('aria-pressed','true');
        ui('tasks').setAttribute('aria-pressed','false');
        ui('library').hidden=!provider && ui('tasks').hidden;
        ui('find').hidden=ui('recent').hidden=!provider;
        ui('subject').textContent=provider?'新建对话':'选择 Agent';
        ui('work').hidden=!provider;
        ui('new').hidden=!canSend;
        ui('empty').hidden=!!provider;
        ui('empty').textContent=!reachable?'当前设备未连接，请选择其他设备。':'当前设备未提供可用的 Agent 会话，请在节点管理中检查 Agent 状态。';
        ui('search').value='';
        ui('archived').checked=false;
        for(const name of ['archive-option','skip-option','write-option']) ui(name).hidden=cc;
        ui('cc-mode').hidden=!enhanced;
        ui('delivery').hidden=!cc;
        ui('models').hidden=ui('model').hidden=cc&&!enhanced;
        ui('cc-policy').hidden=!cc||enhanced;
        ui('project').hidden=true;
        if(!cc)ui('project').replaceChildren(new Option('全部节点目录',''));
        scopeControls(page);
        ui('older').hidden=ui('more').hidden=ui('reload').hidden=ui('receipt').hidden=true;
        note('status','');
        note('notice','');
        if (!provider) {
            ui('archive-option').hidden=true;
            if (!ui('tasks').hidden) library(true);
        }
        if (cc) loadProjects(page);
        else if (provider && !openingProject) { restore(page); list(); }
    }
    let deviceStamp;
    function devices(options,selected) {
        const next=JSON.stringify(options);
        if (next!==deviceStamp) {
            deviceStamp=next;
            ui('device').replaceChildren(...options.map(([id,name])=>new Option(name,id)));
        }
        ui('device').value=selected;
    }
    return {hide,show,devices,openProject,claudeProject:()=>page?.cc ?
        {project:page.project?.id,session:page.thread?.thread_id}:undefined};
}

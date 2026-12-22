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
        if (!['projects','sessions','history','messages','state','models','limits'].includes(op)) {
            cache.clear();
            return load().finally(cache.clear);
        }
        return cache.read(JSON.stringify([p.owner,provider,op,{...args,refresh:undefined}]),load,op==='state'?2000:15000,force);
    }
    async function list(p,cursor,force) {
        if (!p.cc) return invoke(p,'sessions',{query:p.query,archived:p.archived,cursor},force);
        const project=p.project;
        if (!project) return {sessions:[],owner_account:p.account,warning:'填写执行目录即可新建 Claude Code 会话。'};
        const result=await invoke(p,'sessions',{id:project.id,refresh:force},force);
        const query=p.query.toLowerCase();
        const sessions=result.sessions.filter(row=>
            (!p.managed || row.route_id) && [row.title,row.session_id,row.summary,row.first_prompt].some(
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
            turns:[{messages:result.messages}]};
    }
    async function sendClaude(p,workspace,text,current) {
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
        p.unconfirmed=ref;
        const result=await invoke(p,'send',{...ref,text});
        if (result.session_id!==ref.session || !result.id) throw Error('未收到匹配的发送回执。');
        p.unconfirmed=null;
        return ref;
    }
    return {invoke,list,history,sendClaude,clear:cache.clear};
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
    ui('prompt').onkeydown=e=>{
        if (e.key==='Enter' && !e.isComposing && (e.ctrlKey || e.metaKey)) {
            e.preventDefault();
            ui('compose').requestSubmit();
        }
    };
    let page, stamp, listSeq = 0, readSeq = 0, modelSeq = 0, submitting = false;
    const drafts = new Map(), preferences=new Map(), selections=new Map(), client=agentSessionClient(request);
    let followTimer,followVersion=0;
    function stopFollowing() { clearTimeout(followTimer); ++followVersion; }
    function follow(p,ref) {
        stopFollowing();
        const version=followVersion;
        const current=()=>version===followVersion && page===p && p.project?.id===ref.id && p.thread?.thread_id===ref.session;
        let attempts=0;
        async function tick() {
            if (!current()) return;
            if (document.hidden || p.reading || submitting || ui('prompt').matches(':focus') && ui('prompt').value) {
                followTimer=setTimeout(tick,3000);
                return;
            }
            try {
                const result=await client.invoke(p,'state',ref,true);
                if (!current() || result.session_id!==ref.session) return;
                const phase=result.phase;
                const active=['working','queued','starting','stopping'].includes(phase);
                if (!active || attempts%3===1) await read(false,true);
                if (!current()) return;
                if (active && ++attempts<60) {
                    note('status','Claude Code 正在处理…');
                    followTimer=setTimeout(tick,3000);
                } else {
                    note('status',active?'仍在执行，可刷新对话或打开协作台。':
                        'Claude Code · '+phaseText(phase)+'。交互与权限确认请打开协作台。');
                    list(false,true);
                }
            } catch (e) { if(current()) note('status',e.message,true); }
        }
        followTimer=setTimeout(tick,1500);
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
        return body;
    }
    function note(id,text,error=false) {
        ui(id).textContent = text;
        ui(id).classList.toggle('error',error);
    }
    function draftKey(p) { return JSON.stringify([p.owner,p.provider,p.project?.id,p.thread?.thread_id]); }
    function selectionKey(p) { return JSON.stringify([p.owner,p.provider,p.project?.id,p.target.connection]); }
    function restore(p) {
        select(selections.get(selectionKey(p)) || null,{restore:true});
    }
    function remember() {
        if (!page || !page.canSend || (!page.ready && !page.thread)) return;
        const key = draftKey(page);
        if (ui('prompt').value || (!page.thread && ui('dir').value))
            drafts.set(key,{text:ui('prompt').value,dir:ui('dir').value,binding:page.binding});
        else drafts.delete(key);
    }
    function controls() {
        const busy = submitting || !page.ready || page.reading;
        ui('compose').hidden = !page.canSend || !page.ready;
        for (const id of ['dir','prompt','mode','model','effort','write','skip','models','send']) ui(id).disabled = busy;
        ui('send').textContent = submitting ? '提交中…' : page.cc || ui('write').value!=='read_only' ? '发送' : '只读发送';
        ui('device').disabled=submitting;
        ui('mode').hidden = page.cc || !page.thread;
        ui('project').disabled=submitting || !!page.loadingProjects;
        for (const b of ui('providers').children) b.disabled=submitting;
        ui('dir').readOnly = !!page.thread || !!page.binding;
        ui('location').textContent=page.binding?.name || '工作目录';
        ui('location').title=page.binding?.name || '';
        for (const id of ['choose','browse']) {
            ui(id).hidden=!!page.thread;
            ui(id).disabled=busy;
        }
        ui('choose').textContent=page.binding?'取消绑定':'选择项目';
        ui('skip-option').hidden=page.cc || !!page.binding;
        ui('models').disabled = busy || page.loadingModels;
        ui('reload').disabled = ui('older').disabled = submitting || page.reading;
        ui('reload').hidden = !page.thread;
        ui('new').disabled = submitting || !page.canSend || !!page.loadingProjects;
        ui('receipt').hidden = !page.task;
        ui('receipt').disabled = submitting;
    }
    function resetModels() {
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
        page.thread = thread;
        if (thread) selections.set(selectionKey(page),thread);
        else selections.delete(selectionKey(page));
        page.task = null;
        page.reading = false;
        page.ready = !thread && !page.loadingProjects;
        page.before = null;
        ++readSeq;
        const draft = drafts.get(draftKey(page));
        page.binding=thread ? thread.binding : draft?.binding;
        ui('subject').textContent = thread ? thread.title || thread.thread_id : '新建对话';
        ui('dir').value = thread ? thread.workspace || '' : draft?.dir || page.project?.workspace || page.lastDir || '';
        ui('prompt').value = draft?.text || '';
        ui('skip').checked = false;
        ui('write').value=page.permission || 'auto_review';
        if (!submitted && !sameThread) resetModels();
        ui('mode').value = 'resume';
        if (!submitted) ui('items').replaceChildren();
        ui('older').hidden = true;
        for (const row of ui('list').children) row.setAttribute('aria-current',String(row.dataset.id===thread?.thread_id));
        note('status','');
        controls();
        if (thread) read();
        else {
            const start=node('div','','agent-start');
            start.append(consoleIcon('bot'),node('h3',page.canSend?'今天想做什么？':'选择一条对话'),
                node('p',page.canSend?'在 '+page.target.name+' 上使用 '+page.label : '从会话列表中查看历史。'));
            ui('items').append(start);
        }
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
            p.lastDir=p.thread.workspace;
            ui('dir').value=p.thread.workspace || '';
            ui('subject').textContent=result.thread.title || thread.title || thread.thread_id;
            const log=ui('log'), items=ui('items'), height=log.scrollHeight;
            const rows=[];
            for (const turn of result.turns) for (const m of turn.messages)
                rows.push(node('strong',m.role==='user'?'你':p.label),m.role==='user'?node('p',m.text,'agent-user'):reply(m.text));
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
            const result=await client.list(p,p.cursor || undefined,force);
            if (p!==page || ticket!==listSeq) return;
            if (p.account && p.account!==result.owner_account) throw Error('执行账户已变化，请重新选择设备。');
            p.account=result.owner_account;
            if (!more) ui('list').replaceChildren();
            for (const thread of result.sessions) {
                const b=node('button','');
                b.type='button';
                b.dataset.id=thread.thread_id;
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
        if (!p?.ready || !p.canSend || submitting || p.reading || !ui('prompt').value.trim()) return;
        if (p.cc) { await submitClaude(p); return; }
        const args={workspace:ui('dir').value.trim(),task:ui('prompt').value,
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
        if (args.model && !ui('effort').hidden && ui('effort').value) args.reasoning_effort=ui('effort').value;
        submitting=true;
        controls();
        const key=draftKey(p);
        try {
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
            p.task=result.task.id;
            note('status',result.record.submission_warning || '已受理 · '+p.task);
            nodeManagement.clearTasks();
            if (!p.thread) ui('items').replaceChildren();
            ui('items').append(node('strong','你'),node('p',args.task,'agent-user'));
            ui('log').scrollTop=ui('log').scrollHeight;
            p.ready=false;
            followTask(p,p.task,result.record);
        } catch(e) {
            if (page===p) note('status',e.message+(p.task?' 请先核对原任务，相同内容重试会复用编号。':''),true);
        } finally { submitting=false; if (page) controls(); }
    };
    function setWorkspace(path,binding) {
        page.binding=binding;
        ui('dir').value=path;
        ui('skip').checked=false;
        resetModels();
        controls();
    }
    ui('dir').oninput=()=>{ resetModels(); controls(); };
    const dialog=ui('dialog'), options=ui('options');
    let dialogVersion=0;
    async function showOptions(title,load) {
        const p=page, ticket=++dialogVersion;
        const current=()=>page===p && dialog.open && ticket===dialogVersion;
        ui('dialog-title').textContent=title+' · '+p.target.name;
        options.textContent='读取中…';
        dialog.showModal();
        try {
            const rows=await load(p,current);
            if (current()) options.replaceChildren(...rows);
        } catch(e) { if (current()) options.textContent=e.message; }
    }
    ui('choose').onclick=()=>{
        if (page.binding) return setWorkspace('');
        showOptions('选择织域项目',async(p,current)=>{
            const dirs=await projectView.agentDirectories(p.target,current);
            if (!dirs.length) return ['该设备暂无已登记的项目目录。请在项目页添加目录，或使用「浏览目录」。'];
            const rows=dirs.map(item=>{
                const button=node('button','');
                const path=item.project.working_directory;
                button.append(node('strong',item.name),node('small',path));
                button.onclick=()=>{
                    if (!current() || p.thread || submitting) return;
                    setWorkspace(path,item);
                    dialog.close();
                };
                return button;
            });
            if (!p.cc) rows.unshift(node('small','选择主目录。此设备上同项目的其他可用目录也会加入 Codex 工作区。'));
            return rows;
        });
    };
    ui('browse').onclick=async()=>{
        const p=page, ticket=readSeq;
        const current=()=>page===p && ticket===readSeq && !p.thread && !submitting;
        try {
            await projectView.agentDirectories(p.target,current,path=>{if(current()) setWorkspace(path);});
        } catch(e) { if(current()) note('status',e.message,true); }
    };
    ui('quota').onclick=()=>showOptions('Codex 限额',async p=>{
        if (!p.target.caps.includes('agent.codex.limits.v1')) return ['请先将执行设备更新到支持限额查询的版本。'];
        const result=await client.invoke(p,'limits',{},true);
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
    ui('models').onclick=async()=>{
        const p=page, ticket=++modelSeq;
        p.loadingModels=true;
        controls();
        try {
            const data=await client.invoke(p,'models',{workspace:ui('dir').value.trim() || undefined});
            if (p!==page || ticket!==modelSeq) return;
            const model=ui('model').value, effort=ui('effort').value;
            p.models=data.models.filter(m=>m.slug);
            ui('model').replaceChildren(new Option('默认模型',''),...p.models.map(m=>new Option(m.display_name||m.slug,m.slug)));
            if (p.models.some(m=>m.slug===model)) ui('model').value=model;
            ui('model').onchange();
            if ([...ui('effort').options].some(o=>o.value===effort)) ui('effort').value=effort;
        } catch(e) { if (page===p && ticket===modelSeq) note('status',e.message,true); }
        finally { if (page===p && ticket===modelSeq) { p.loadingModels=false; controls(); } }
    };
    ui('model').onchange=()=>{
        const selected=page.models.find(m=>m.slug===ui('model').value);
        const levels=selected?.supported_reasoning_levels?.map(x=>x.effort).filter(Boolean) || [];
        ui('effort').hidden=!levels.length;
        ui('effort').replaceChildren(new Option('默认强度',''),...levels.map(level=>new Option(level,level)));
    };
    ui('write').onchange=()=>{page.permission=ui('write').value;controls();};
    ui('reload').onclick=()=>read(false,true);
    ui('older').onclick=()=>read(true);
    ui('new').onclick=()=>{
        if(narrow()) fold(true);
        if (page.managed) library(false);
        select(null);
        ui('prompt').focus();
    };
    function library(managed) {
        if (!page || page.loadingProjects) return;
        page.managed=managed;
        ui('tasks').setAttribute('aria-pressed',String(managed));
        ui('recent').setAttribute('aria-pressed',String(!managed));
        ui('archive-option').hidden=page.cc || managed;
        ui('find').hidden=managed && !page.cc;
        list();
    }
    ui('tasks').onclick=()=>library(true);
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
                const b=node('button','');
                b.title=job.id;
                b.dataset.id=job.id;
                b.append(node('strong',job.title || job.task || job.cwd || job.workspace || job.id),
                    node('small',taskLabel(job.phase)+' · '+job.id.slice(-12)));
                b.onclick=()=>{
                    if (p!==page || submitting) return;
                    if (!p.provider) return openTasks(p.target.device,job.id);
                    if (narrow()) fold(true);
                    remember();
                    ++readSeq;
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
            note('notice',data.total?'':'此账户暂无派单');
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
                    await nodeManagement.readTasks({id:p.target.device,connection:p.target.connection},id,!first);
                if (!current()) return;
                if (task.phase==='complete' && task.codex_session_id && !ui('prompt').value) {
                    if (initial) client.clear();
                    select({thread_id:task.codex_session_id,binding:initial?p.binding:undefined},{submitted:!!initial});
                    // Worker content[0] is the machine-readable receipt. Show the reply
                    // immediately while the native transcript loads over the network.
                    const answer=task.result?.content?.[1];
                    if (answer?.type==='text' && answer.text && !task.result.isError) {
                        ui('items').append(node('strong','Codex'),reply(answer.text));
                        ui('log').scrollTop=ui('log').scrollHeight;
                    }
                    if (initial) list();
                    return;
                }
                const output=task.result?.content?.map(m=>m.text).filter(Boolean).join('\n\n') || task.error;
                if (output) ui('items').replaceChildren(node('strong','Codex'),reply(output));
                note('status',taskLabel(task.phase)+(task.phase==='waiting_input'?' · 打开原任务处理交互':'')+' · '+id);
                if (['running','queued','waiting_input'].includes(task.phase))
                    followTimer=setTimeout(tick,3000);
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
    ui('refresh').onclick=()=>page.cc ? loadProjects(page,true) : list(false,true);
    ui('more').onclick=()=>list(true);
    ui('project').onchange=()=>{
        remember();
        page.ready=false;
        page.thread=null;
        page.project=page.projects.find(item=>item.id===ui('project').value);
        preferences.set(page.key,{provider:page.provider,project:page.project?.id});
        restore(page);
        list();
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
            const ref=await client.sendClaude(p,workspace,text,()=>page===p);
            if (!ref || page!==p) return;
            drafts.delete(key);
            ui('prompt').value='';
            if (ref.id!==p.project?.id) {
                p.project={id:ref.id,workspace,name:workspace};
                p.projects.push(p.project);
                ui('project').append(new Option(workspace,ref.id));
                ui('project').hidden=false;
                ui('project').value=ref.id;
            }
            submitting=false;
            select({thread_id:ref.session,workspace,managed:true,binding:p.binding,title:p.thread?.title || text.slice(0,80)});
            list(false,true);
            follow(p,ref);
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
            const preferred=p.project?.id || preferences.get(p.key)?.project || result.selected;
            const project=p.projects.find(row=>row.id===preferred) || p.projects[0];
            ui('project').replaceChildren(...p.projects.map(row=> {
                const item=new Option(row.name || row.workspace,row.id);
                item.title=row.workspace;
                return item;
            }));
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
    function hide() {
        if (!page) return;
        if (dialog.open) dialog.close();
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
        selections.clear();
        if (page && e.detail.has(page.target.device)) hide();
    });
    function show(target,claude,preferred) {
        const owner=[target.device,target.account,...target.identity];
        const key=JSON.stringify(owner);
        const caps=target.caps;
        const reachable=target.local || !!target.connection;
        const providers=[];
        if (reachable && caps.includes('agent.codex.history.v1')) providers.push(['codex','Codex']);
        if (reachable && caps.includes('agent.claude-code.console')) providers.push(['claude','Claude Code']);
        const choice=preferred || preferences.get(key)?.provider;
        const [provider,label]=providers.find(([id])=>id===choice) || providers[0] || [];
        const next=JSON.stringify([owner,target.connection,providers,provider,caps.includes('agent.codex.delegate'),caps.includes('agent.codex.limits.v1'),
            caps.includes('terminal.background.v1'),caps.includes('agent.codex.owned.v1'),caps.includes('agent.claude-code.history')]);
        ui('title').textContent=target.name || 'Agent';
        if (claude) claude.textContent='打开协作台';
        ui('claude').replaceChildren(...(claude && provider==='claude'?[claude]:[]));
        if (stamp===next) return;
        hide();
        stamp=next;
        const cc=provider==='claude';
        ui('quota').hidden=provider!=='codex';
        const canSend=cc || !!provider && caps.includes('agent.codex.delegate') && caps.includes('terminal.background.v1');
        page={target,key,owner,provider,label,cc,canSend,account:target.account || undefined,projects:[]};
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
        ui('search').placeholder=cc?'搜索会话名称或编号':'搜索对话内容';
        ui('archived').checked=false;
        for(const name of ['archive-option','models','model','skip-option','write-option']) ui(name).hidden=cc;
        ui('cc-policy').hidden=!cc;
        ui('project').hidden=true;
        ui('older').hidden=ui('more').hidden=ui('reload').hidden=ui('receipt').hidden=true;
        note('status','');
        note('notice','');
        if (!provider) {
            ui('archive-option').hidden=true;
            if (!ui('tasks').hidden) library(true);
        }
        if (cc) loadProjects(page);
        else if (provider) { restore(page); list(); }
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
    return {hide,show,devices,claudeProject:()=>page?.cc ? page.project?.id : undefined};
}

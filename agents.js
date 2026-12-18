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
function clearAgentReceipt(receipt) {
    if (sessionStorage.getItem(receipt.key) === receipt.id)
        sessionStorage.removeItem(receipt.key);
}

function createAgentPage(request, openTasks) {
    const ui = name => document.getElementById('agents-' + name);
    let page, stamp, listSeq = 0, readSeq = 0, modelSeq = 0, submitting = false;
    const drafts = new Map();
    const node = (tag,text,cls='') => {
        const el = document.createElement(tag);
        el.textContent = text;
        el.className = cls;
        return el;
    };
    function note(id,text,error=false) {
        ui(id).textContent = text;
        ui(id).classList.toggle('error',error);
    }
    function invoke(p,op,params) {
        return request({action:'agent-codex',id:'agent.codex.'+op,arguments:{
            device:p.target.device,connection:p.target.connection,owner_account:p.account,...params
        }});
    }
    function draftKey(p) { return JSON.stringify([p.owner,p.thread?.thread_id]); }
    function remember() {
        if (!page || !page.ready) return;
        const key = draftKey(page);
        if (ui('prompt').value || (!page.thread && ui('dir').value))
            drafts.set(key,{text:ui('prompt').value,dir:ui('dir').value});
        else drafts.delete(key);
    }
    function controls() {
        const busy = submitting || !page.ready || page.reading;
        ui('compose').hidden = !page.canSend || !page.ready;
        for (const id of ['dir','prompt','mode','model','write','skip','models','send']) ui(id).disabled = busy;
        ui('send').textContent = submitting ? '提交中…' : ui('write').checked ? '写入派单' : '只读派单';
        ui('mode').hidden = !page.thread;
        ui('dir').readOnly = !!page.thread;
        ui('models').disabled = busy || page.loadingModels;
        ui('reload').disabled = ui('older').disabled = submitting || page.reading;
        ui('reload').hidden = !page.thread;
        ui('new').disabled = submitting || !page.canSend;
        ui('receipt').hidden = !page.task;
        ui('receipt').disabled = submitting;
    }
    function resetModels() {
        ++modelSeq;
        page.loadingModels=false;
        ui('model').replaceChildren(new Option('默认模型',''));
    }
    function select(thread,initial=false) {
        if (!page || (submitting && !initial)) return;
        remember();
        page.thread = thread;
        page.task = null;
        page.reading = false;
        page.ready = !thread;
        page.before = null;
        ++readSeq;
        const draft = drafts.get(draftKey(page));
        ui('subject').textContent = thread ? thread.title || thread.thread_id : '新建 Codex 会话';
        ui('dir').value = thread ? thread.workspace || '' : draft?.dir || '';
        ui('prompt').value = draft?.text || '';
        ui('write').checked = ui('skip').checked = false;
        resetModels();
        ui('mode').value = 'resume';
        ui('items').replaceChildren();
        ui('older').hidden = true;
        for (const row of ui('list').children) row.setAttribute('aria-current',String(row.dataset.id===thread?.thread_id));
        note('status','');
        controls();
        if (thread) read();
        else ui('items').append(node('p',page.canSend ? '选择左侧原生会话继续工作，或填写执行目录并发送第一条指令。' : '选择会话查看历史。','quiet'));
    }
    async function read(older=false) {
        const p=page, thread=p.thread;
        if (!thread || submitting || p.reading) return;
        remember();
        const ticket=++readSeq;
        const cursor=older ? p.before : undefined;
        p.reading=true;
        controls();
        note('status','正在读取原生历史…');
        try {
            const result=await invoke(p,'history',{thread_id:thread.thread_id,cursor,limit:5});
            if (page!==p || readSeq!==ticket) return;
            if (result.thread.thread_id!==thread.thread_id || result.owner_account!==p.account ||
                (thread.workspace && result.thread.workspace!==thread.workspace)) throw Error('执行账户或工作目录已变化，请刷新列表。');
            thread.workspace=result.thread.workspace;
            ui('dir').value=thread.workspace || '';
            ui('subject').textContent=result.thread.title || thread.title || thread.thread_id;
            const log=ui('log'), items=ui('items'), height=log.scrollHeight;
            const rows=[];
            for (const turn of result.turns) for (const m of turn.messages)
                rows.push(node('strong',m.role==='user'?'你':'Codex'),node('p',m.text,m.role==='user'?'agent-user':''));
            if (older) items.prepend(...rows);
            else items.replaceChildren(...rows);
            p.before=result.next_cursor;
            ui('older').hidden=!p.before;
            log.scrollTop=older ? log.scrollTop+log.scrollHeight-height : log.scrollHeight;
            if (!older) p.activeTurn=result.turns.at(-1)?.status==='inProgress';
            p.ready=!!thread.workspace && !p.activeTurn && result.thread.status!=='active';
            note('status', !thread.workspace ? '原会话缺少工作目录，仅供查看。' :
                !p.ready ? '原线程正在执行，暂时只读。' : '仅查看历史不会启动模型。请先确认其他客户端没有正在执行的轮次。');
        } catch(e) {
            if (page!==p || readSeq!==ticket) return;
            if (!older) p.ready=false;
            note('status',e.message,true);
        } finally {
            if (page===p && readSeq===ticket) { p.reading=false; controls(); }
        }
    }
    async function list(more=false) {
        const p=page, ticket=++listSeq;
        if (!more) {
            p.query=ui('search').value.trim();
            p.archived=ui('archived').checked;
            p.cursor=null;
            ui('list').replaceChildren();
        }
        ui('more').hidden=true;
        note('notice','正在查询…');
        try {
            const result=await invoke(p,'sessions',{query:p.query,archived:p.archived,cursor:p.cursor || undefined});
            if (p!==page || ticket!==listSeq) return;
            if (p.account && p.account!==result.owner_account) throw Error('执行账户已变化，请重新选择设备。');
            p.account=result.owner_account;
            for (const thread of result.sessions) {
                const b=node('button','');
                b.type='button';
                b.dataset.id=thread.thread_id;
                b.setAttribute('aria-current',String(thread.thread_id===p.thread?.thread_id));
                b.title=[thread.title,thread.workspace,thread.thread_id].join('\n');
                const date=thread.updated_at ? new Date(thread.updated_at*1000).toLocaleDateString() : '';
                b.append(node('strong',thread.title || thread.thread_id),node('small',[date,thread.workspace].filter(Boolean).join(' · ')));
                b.onclick=()=>select(thread);
                ui('list').append(b);
            }
            p.cursor=result.next_cursor;
            note('notice',ui('list').childElementCount ? '' : '暂无匹配会话');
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
        const args={workspace:ui('dir').value.trim(),task:ui('prompt').value,
            write:ui('write').checked,skip_git_repo_check:ui('skip').checked};
        if (p.thread) args.session={thread_id:p.thread.thread_id,action:ui('mode').value};
        if (ui('model').value) args.model=ui('model').value;
        submitting=true;
        controls();
        const key=draftKey(p);
        try {
            const receipt=await agentReceipt([p.owner,p.thread?.thread_id],args);
            if (page!==p) return;
            p.task='codex_'+receipt.id;
            note('status','正在提交到 '+p.target.name+'…');
            const result=await invoke(p,'submit',{...args,request_id:receipt.id});
            if (result.task?.id!==p.task || result.record?.id!==p.task ||
                (p.account && result.task.owner_account!==p.account) ||
                (!p.target.local && result.task.owner_device!==p.target.device))
                throw Error('任务回执与提交编号或执行账户不一致。');
            if (!result.record.submission_warning) clearAgentReceipt(receipt);
            drafts.delete(key);
            if (page!==p) return;
            ui('prompt').value='';
            ui('write').checked=false;
            p.task=result.task.id;
            note('status',result.record.submission_warning || '已受理 · '+p.task);
            showReceipt();
        } catch(e) {
            if (page===p) note('status',e.message+(p.task?' 请先核对原任务，相同内容重试会复用编号。':''),true);
        } finally { submitting=false; if (page) controls(); }
    };
    ui('dir').oninput=()=>{ resetModels(); controls(); };
    ui('models').onclick=async()=>{
        const p=page, ticket=++modelSeq;
        p.loadingModels=true;
        controls();
        try {
            const data=await invoke(p,'models',{workspace:ui('dir').value.trim() || undefined});
            if (p!==page || ticket!==modelSeq) return;
            ui('model').replaceChildren(new Option('默认模型',''),...data.models.filter(m=>m.slug).map(m=>new Option(m.display_name||m.slug,m.slug)));
        } catch(e) { if (page===p && ticket===modelSeq) note('status',e.message,true); }
        finally { if (page===p && ticket===modelSeq) { p.loadingModels=false; controls(); } }
    };
    ui('write').onchange=controls;
    ui('reload').onclick=()=>read();
    ui('older').onclick=()=>read(true);
    ui('new').onclick=()=>select(null);
    ui('tasks').onclick=()=>openTasks(page.target.device);
    function showReceipt() {
        const p=page, task=p.task, selection=readSeq;
        const current=()=>page===p && task===p.task && readSeq===selection && !ui('prompt').value;
        openTasks(p.target.device,task,record=>{
            if (!current() || submitting) return;
            list();
            select({thread_id:record.codex_session_id});
        });
    }
    ui('receipt').onclick=showReceipt;
    ui('find').onsubmit=e=>{ e.preventDefault(); list(); };
    ui('archived').onchange=ui('refresh').onclick=()=>list();
    ui('more').onclick=()=>list(true);
    function hide() {
        remember();
        page=null;stamp=null;
        ui('items').replaceChildren();
        ui('list').replaceChildren();
        ui('prompt').value=ui('dir').value=ui('subject').textContent='';
    }
    return {hide,show(target,claude) {
        const owner=[target.device,target.account,...target.identity];
        const next=JSON.stringify([owner,target.connection,target.caps,target.name,!!claude,claude?.disabled]);
        if (stamp===next) return;
        hide();
        stamp=next;
        const caps=target.caps;
        const reachable=target.local || !!target.connection;
        const history=reachable && caps.includes('agent.codex.history.v1');
        const canSend=history && caps.includes('agent.codex.delegate') && caps.includes('terminal.background.v1');
        page={target,owner,canSend,account:target.account || undefined};
        ui('title').textContent=target.name || 'Agent';
        ui('context').textContent=[target.account,history?'Codex 原生会话':'',claude?'Claude Code':''].filter(Boolean).join(' · ');
        ui('tasks').hidden=!reachable || !caps.includes('agent.codex.owned.v1');
        ui('claude').replaceChildren(...(claude?[claude]:[]));
        ui('work').hidden=!history;
        ui('new').hidden=!canSend;
        ui('empty').hidden=history;
        ui('empty').textContent=reachable?'当前设备未公布 Codex 原生会话能力。请检查节点版本、CLI 和登录状态。':'当前设备未连接。';
        ui('search').value='';
        ui('archived').checked=false;
        if (history) { select(null,true); list(); }
    }};
}

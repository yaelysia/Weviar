'use strict';

// Management has its own selected target and in-flight state; ordinary panel
// refreshes must not replace unsaved fields or redirect a pending operation.
const nodeManagement = (() => {
    const $m = id => document.getElementById('management-' + id);
    let target, label, page, generation = 0, pending = false, selectedCloud = '', processQuery = '', monitorTimer;
    let batchRows = [], batchCatalog, snapshotTimer, projectTask, onTaskComplete, snapshotRead = 0, confirming = false;
    let batchProvider='direct', singleProvider='direct', singleCatalog=null;
    const retained = new Map();
    let taskReads;
    function clearTasks() { taskReads?.clear(); }
    const batchSelected = new Set(), batchStatus = new Map();
    const groups = [
        ['运行与维护', [['node','节点与更新'],['processes','进程监控'],['power','电源控制'],['logs','运行日志']]],
        ['服务与能力', [['cloud','云盘配置'],['agents','Agent 状态']]],
        ['系统与网络', [['network','网络与路由'],['config','节点配置'],['environment','运行环境']]]
    ];
    const dialog = $m('dialog');
    function setPending(value) {
        pending = value;
        $m('body').inert = value;
        $m('refresh').disabled = value;
        $m('body').setAttribute('aria-busy', String(value));
        $m('tabs').querySelectorAll('button').forEach(b=>{b.disabled=value;});
    }
    function message(value) { $m('message').textContent = value || ''; $m('message').hidden = !value; }
    function field(name, value, type='text') {
        const input = create('input'); input.type = type; input.value = value ?? '';
        input.setAttribute('aria-label', name); return el('label','management-field',name,input);
    }
    function control(name, fn, impact = '') {
        const item = button(name, async () => {
            if (pending || confirming) return;
            if (impact) {
                const ticket = generation;
                let accepted;
                confirming = true;
                try {
                    accepted = await window.WeviarUI.confirm({title:name, description:'目标：' + label,
                        impact, confirmLabel:'确认执行'});
                } finally {
                    if (ticket === generation) confirming = false;
                }
                if (!accepted || ticket !== generation || !dialog.open || pending || !item.isConnected || item.disabled) return;
            }
            return fn();
        }, impact ? 'danger' : '');
        return item;
    }
    function row(name, detail, ...controls) {
        return el('div','setting-row',el('div','grow',el('strong','',name),el('p','quiet',detail)),el('div','actions',...controls));
    }
    function bindTarget(id) {
        if (id === 'local') return {id};
        const source = snapshot.storage_devices?.find(s => s.id === 'peer/' + id);
        return {id, connection: findPeer(id)?.connection || source?.connection};
    }
    function call(op, params={}) {
        return callTarget(target,op,params);
    }
    async function callTarget({id,connection}, op, params={}) {
        if (id !== 'local' && !connection) throw Error('无法确认设备连接，请刷新设备后重新打开节点管理。');
        return api({action:'node-manage',endpoint:id,connection,operation:op,params});
    }
    function readTasks(device,id,force=false,cursor=0) {
        const local=device.id==='local';
        const member=local?localNativeMember():sharedDevice(device.id);
        const key=JSON.stringify([device.id,device.connection,snapshot.mesh?.domain,
            member?.member,member?.incarnation,local?snapshot.local.ssh_account:findPeer(device.id)?.ssh_user,id,cursor]);
        taskReads ??= agentReadCache();
        return taskReads.read(key,async()=>{
            const result=id ? await callTarget(device,'codex-task-get',{id}) :
                await callTarget(device,'codex-task-list',{limit:100,cursor});
            if (id && result.id!==id) throw Error('派单编号与查询不一致。');
            return result;
        },5000,force);
    }
    function refreshDevice(device) {
        if (device.id === 'local') return load();
        if (bindTarget(device.id).connection === device.connection)
            return perform({action:'check', endpoint:device.id});
    }
    function jobText(job) { return ({idle:'空闲',queued:'已排队',running:'正在执行',waiting_input:'等待交互',unknown:'状态待确认',cancelled:'已取消',complete:'已完成',error:'失败',checking:'检查中',downloading:'下载中',transferring:'传输安装包',verifying:'复核安装包',installing:'目标安装中',switching:'切换中',available:'有可用更新',up_to_date:'已是最新',no_release:'尚无正式发行'})[job?.phase] || job?.phase || '未知'; }
    // Provider selection never changes the chosen target. Legacy targets
    // retain their direct updater; a failed member submission is not retried
    // using a different provider or a different installation method.
    function supportsUpdate(id, cap) {
        const peer=id==='local'?snapshot?.local:(findPeer(id)?.result?.node||findPeer(id)?.last_node);
        return !!peer?.capabilities?.includes(cap);
    }
    function providerChoices(exclude) {
        const rows=[{id:'direct',name:'目标自行下载'}];
        if(exclude!=='local'&&supportsUpdate('local','node.update-provider.v1'))
            rows.push({id:'local',name:'当前节点代下载'});
        for(const p of snapshot?.peers||[]) {
            if(p.endpoint!==exclude&&supportsUpdate(p.endpoint,'node.update-provider.v1')&&bindTarget(p.endpoint).connection)
                rows.push({id:p.endpoint,name:peerName(p)+' 代下载'});
        }
        return rows;
    }
    function providerSelect(choice,exclude,change) {
        const select=create('select');
        select.setAttribute('aria-label','安装包来源');
        for(const p of providerChoices(exclude)){
            const option=create('option',p.name);option.value=p.id;select.append(option);
        }
        select.value=choice;
        select.addEventListener('change',()=>change(select.value));
        return select;
    }
    function providerCatalog(choice, version) {
        const params=version?{version}:{};
        if(version&&choice!=='direct'&&!supportsUpdate(choice,'node.update-alpha.v1'))
            throw Error('提供节点尚不支持实验版在线更新。');
        return choice==='direct'||choice==='local'
            ? api({action:'update-catalog',...params})
            : callTarget(bindTarget(choice),'update-provider-catalog',params);
    }
    function usesProvider(device,status,provider) {
        return provider!=='direct'&&device.id!==provider&&
            !!(status?.capabilities?.includes('node.update-staged.v1')||supportsUpdate(device.id,'node.update-staged.v1'));
    }
    function selectedVersion(catalog,status) {
        if(!catalog?.latest||!status?.version)return null;
        const arch=status.arch||status.platform+'-'+(status.resources?.arch||'').toLowerCase()
            .replace(/^amd64$/,'x86_64').replace(/^aarch64$/,'arm64');
        return catalog.targets.includes(arch)&&compareVersions(status.version,catalog.latest)<0?catalog.latest:null;
    }
    function compareVersions(left,right) {
        const [baseLeft,alphaLeft]=left.split('-alpha.');
        const [baseRight,alphaRight]=right.split('-alpha.');
        return baseLeft.localeCompare(baseRight,'en',{numeric:true})||Number(alphaLeft??1000000)-Number(alphaRight??1000000);
    }
    function alphaField(value) {
        const label=field('实验版版本',value?.includes('-alpha.')?value:'');
        label.querySelector('input').placeholder='0.9.7-alpha.1';
        return label;
    }
    function readAlpha(label) {
        const version=label.querySelector('input').value.trim().replace(/^v/,'');
        if(/^(?:0|[1-9]\d{0,5})\.(?:0|[1-9]\d{0,5})\.(?:0|[1-9]\d{0,5})-alpha\.[1-9]\d{0,5}$/.test(version))return version;
        message('请输入完整实验版版本号，例如 0.9.7-alpha.1。');
    }
    function newUpdateId() {
        return Array.from(crypto.getRandomValues(new Uint8Array(16)),b=>b.toString(16).padStart(2,'0')).join('');
    }
    async function memberInstall(device,version,provider,current,progress) {
        let source=bindTarget(provider);
        const id=newUpdateId();
        let uncertain='';
        try {
            await api({action:'update-distribute',endpoint:device.id,connection:device.connection,version,
                provider,provider_connection:source.connection,request_id:id});
        }catch(e){uncertain=e.message;}
        progress('等待提供节点确认受理'+(uncertain?' · '+uncertain:''));
        const deadline=Date.now()+720000;
        let missing=0;
        while(current()&&Date.now()<deadline){
            try{
                const job=provider==='local'?await api({action:'update-distribution-status',request_id:id}):
                    await callTarget(source,'update-provider-status',{request_id:id});
                missing=0;
                progress(jobText(job)+(job.message?' · '+job.message:''));
                if(job.phase==='complete')return {complete:true};
                if(job.phase==='error')return {error:job.message||'安装包分发失败'};
                if(job.phase==='unknown')return {unknown:true,error:(job.message||'安装结果尚未确认')+' · 原分发任务 '+id};
            }catch(e){
                // Only read the original provider receipt after a lost reply.
                progress('分发状态待确认 · '+e.message);
                if(device.id==='local'){
                    await load().catch(()=>{});
                    const currentSource=bindTarget(provider);
                    if(currentSource.connection)source=currentSource;
                }
                if(uncertain&&++missing>=3)return {unknown:true,error:uncertain+'；请核对原分发任务 '+id};
            }
            await new Promise(resolve=>setTimeout(resolve,2000));
        }
        return {unknown:true,error:'安装结果尚未确认 · '+id};
    }
    async function checkSingleProvider(ticket, version) {
        singleCatalog=null;
        if(singleProvider==='direct'&&!version){
            await action('update-check',{},false);
            if(ticket===generation)await draw(ticket);
            return;
        }
        setPending(true);message('正在读取发行信息…');
        try{
            const catalog=await providerCatalog(singleProvider,version);
            if(ticket!==generation)return;
            singleCatalog=catalog;
            message(catalog.latest?(version?'实验版 ':'稳定版 ')+catalog.latest:'尚无正式发行版');
            await draw(ticket);
        }catch(e){if(ticket===generation){message(e.message);await draw(ticket).catch(()=>{});}}
        finally{if(ticket===generation)setPending(false);}
    }
    async function installSingleProvider(device,version,provider) {
        const ticket=generation,current=()=>ticket===generation&&dialog.open;
        setPending(true);
        try{
            const result=await memberInstall(device,version,provider,current,text=>{if(current())message(text);});
            if(!current())return;
            message(result.complete?'已更新到 '+version:result.error);
            if(result.complete){
                singleCatalog=null;
                // Rebind the management page only after the original task
                // confirms the running version. The backend verified identity.
                await Promise.resolve(refreshDevice(device)).catch(()=>{});
                if(current()){target=bindTarget(device.id);await draw(ticket);}
            }
        }finally{if(current())setPending(false);}
    }
    function watch(op) {
        clearTimeout(monitorTimer);
        const ticket=generation, watched=target, deadline=Date.now()+180000;
        const tick=async()=>{
            if(ticket!==generation||!dialog.open)return;
            if(pending||confirming){monitorTimer=setTimeout(tick,2500);return;}
            setPending(true);
            try {
                const s=await callTarget(watched,'status');
                if(ticket!==generation)return;
                message('目标节点：'+jobText(s.update)+(s.update?.message?' · '+s.update.message:''));
                if(!s.updating&&!['checking','downloading','switching','idle'].includes(s.update?.phase)){
                    if(page==='node')await draw(ticket);
                    if(ticket===generation && (op==='restart'||op==='update-install'))await refreshDevice(watched);
                    return;
                }
            }catch(e){if(ticket===generation)message('目标节点暂未响应，正在重新读取状态。');}
            finally{if(ticket===generation)setPending(false);}
            if(ticket===generation){
                if(Date.now()<deadline)monitorTimer=setTimeout(tick,3000);
                else message('未确认任务最终状态，请手动刷新。');
            }
        };
        monitorTimer=setTimeout(tick,3000);
    }
    async function action(op, params={}, refresh=true) {
        if (pending) return;
        const ticket=generation, device=target;
        setPending(true); message('正在请求 '+label+'…');
        try {
            const value=await call(op,params);
            if (op.startsWith('codex-task-')) clearTasks();
            if(ticket!==generation)return;
            message(value?.message || '目标节点已受理。');
            if(['update-check','update-install','restart'].includes(op))watch(op);
            if(refresh) await draw(ticket);
            if(ticket===generation && ['rename','resources'].includes(op))await refreshDevice(device);
            return value;
        } catch(e) { if(ticket===generation)message(e.message); }
        finally { if(ticket===generation)setPending(false); }
    }
    function nav() {
        const items = [];
        for (const [title, pages] of page === 'batch' ? [['运行与维护', [['batch','批量更新']]]] :
            page==='tasks' ? [['Agent',[['tasks','派单记录']]]] : groups) {
            items.push(el('div','management-group',title));
            for (const [key,name] of pages) {
                const item = control(name, () => {
                    if (page === key) return;
                    generation++;
                    clearTimeout(monitorTimer);
                    clearTimeout(snapshotTimer);
                    page = key;
                    selectedCloud = '';
                    $m('body').replaceChildren();
                    nav();
                    refresh();
                });
                if (key === page) item.setAttribute('aria-current','page');
                item.disabled = pending;
                items.push(item);
            }
        }
        $m('tabs').replaceChildren(...items);
    }
    async function refresh() {
        if(pending)return;
        if(page==='batch'){await runBatch('status');return;}
        const ticket=generation;setPending(true);message('正在读取 '+label+'…');
        try { const warning=await draw(ticket); if(ticket===generation)message(warning); }
        catch(e){if(ticket===generation)message(e.message);}
        finally{if(ticket===generation)setPending(false);}
    }
    function ticketForm(taskId, request, answered, respond) {
        const form=el('form','project-ticket',el('h4','',request.approval?'待审批':'待回答'));
        if (request.details) form.append(el('pre','project-task-output',JSON.stringify(request.details,null,2)));
        const fields=new Map();
        for (const q of request.questions || []) {
            const options=q.options || [];
            const input=create(options.length && !q.isOther?'select':'input');
            if (input.tagName==='SELECT') {
                const blank=create('option','请选择'); blank.value=''; input.append(blank);
                for (const option of options) {
                    const choice=create('option',option.label+(option.description?' · '+option.description:''));
                    choice.value=option.label; input.append(choice);
                }
            } else {
                input.type=q.isSecret?'password':'text';
                if (options.length) input.placeholder=options.map(item=>item.label).join(' / ');
            }
            input.required=true;
            fields.set(q.id,input);
            form.append(el('label','',q.question,input));
        }
        const submit=create('button','提交答复','primary'); submit.type='submit'; form.append(submit);
        form.addEventListener('submit',async event=>{
            event.preventDefault();
            if (form.inert || (!respond && pending) || !form.isConnected) return;
            const answers=Object.fromEntries([...fields].map(([key,field])=>[key,field.value]));
            const params={id:taskId,request_id:request.id,answers};
            if (respond) {
                form.inert=true;
                try {await respond(params);await answered();}
                catch(e) {form.inert=false;form.append(el('p','error',e.message));}
                return;
            }
            const accepted=await action('codex-task-respond',params,false);
            if (accepted && form.isConnected) {form.inert=true;await answered();}
        });
        return form;
    }

    async function monitorCodexTasks(ticket, panel, detail) {
        clearTimeout(snapshotTimer);
        const watched=target;
        const current=()=>ticket===generation && dialog.open && panel.isConnected;
        const active=t=>['running','queued','waiting_input','unknown'].includes(t.phase);
        let previous, detailRead=0, displayedPhase, displayedContent;
        const answered=new Set(), forms=new Map();
        async function readTask(id,force=true) {
            if (projectTask!==id) {
                displayedContent=displayedPhase=undefined;
                forms.clear(); answered.clear();
                detail.replaceChildren(el('p','quiet','正在读取任务…'));
            }
            projectTask=id;
            const version=++detailRead;
            const isCurrent=()=>current() && detailRead===version;
            try {
                const task=await readTasks(watched,id,force);
                if (!isCurrent()) return;
                displayedPhase=task.phase;
                if (task.phase==='complete' && task.codex_session_id && onTaskComplete?.id===task.id) {
                    const notify=onTaskComplete.notify;
                    onTaskComplete=null;
                    notify(task);
                }
                const output=task.result?.content?.map(entry=>entry.text).filter(Boolean).join('\n\n') ||
                    task.error || task.message || '';
                const requests=(task.pending || []).filter(q=>!answered.has(q.id));
                const content=JSON.stringify([task.id,task.phase,output,requests.map(q=>q.id)]);
                if (displayedContent===content) return;
                displayedContent=content;
                const liveIds=new Set(requests.map(q=>q.id));
                for (const key of forms.keys()) if (!liveIds.has(key)) forms.delete(key);
                for (const q of requests) if (!forms.has(q.id)) {
                    forms.set(q.id,ticketForm(id,q,async()=>{
                        answered.add(q.id);
                        await readTask(id);
                    }));
                }
                detail.replaceChildren(el('div','setting-row',el('strong','grow',task.id),jobText(task),
                    control('刷新任务',()=>readTask(id))),...(output?[el('pre','project-task-output',output)]:[]),
                    ...requests.map(q=>forms.get(q.id)));
            } catch(error) {
                if (isCurrent()) {
                    displayedContent=undefined;
                    detail.replaceChildren(el('p','notice error',error.message),control('重试读取任务',()=>readTask(id)));
                }
            }
        }
        async function poll(first=false) {
            if(!current())return;
            if(!first && (pending||confirming||document.hidden)){snapshotTimer=setTimeout(poll,2500);return;}
            try {
                const tasks=await readTasks(watched,null,!first || page==='agents');
                if(!current())return;
                if(!first && (pending||confirming)){snapshotTimer=setTimeout(poll,2500);return;}
                const version=JSON.stringify(tasks);
                if(previous!==version){
                    panel.replaceChildren(el('h3','','实际执行账户的 Codex 任务'),
                        el('p','quiet','任务 '+tasks.jobs.length+' / '+tasks.total+' · 运行及等待交互的任务优先显示；完整列表可通过 MCP list_tasks 查询。'),
                        ...tasks.jobs.map(t=>row(t.id,jobText(t)+' · '+(t.cwd||t.workspace||'')+
                            (t.cancel_requested?' · 已请求取消':''),control('查看任务',()=>readTask(t.id)),...(active(t)&&!t.cancel_requested?
                                [control('取消任务',()=>action('codex-task-cancel',{id:t.id}), '将请求停止任务 ' + t.id + '。')]:[]))));
                    previous=version;
                }
                const selected=tasks.jobs.find(t=>t.id===projectTask);
                if(projectTask && !first && (displayedPhase==='waiting_input' || !displayedContent ||
                        (selected && displayedPhase!==selected.phase) || (!selected && active({phase:displayedPhase}))))
                    await readTask(projectTask);
                if(current() && (tasks.jobs.some(active) || active({phase:displayedPhase})))snapshotTimer=setTimeout(poll,3000);
            } catch(e) {
                if(!current())return;
                previous=undefined;
                panel.replaceChildren(el('p','quiet','未确认 Codex 任务：'+e.message));
                if(!first)snapshotTimer=setTimeout(poll,8000);
            }
        }
        await Promise.all([projectTask && readTask(projectTask,false),poll(true)]);
        if (current() && active({phase:displayedPhase})) {
            clearTimeout(snapshotTimer);
            snapshotTimer=setTimeout(poll,3000);
        }
    }
    // Refresh only the CLI rows. Codex task forms on the same page must keep their input.
    function monitorAgents(ticket,panel,agents) {
        const current=()=>ticket===generation && dialog.open && panel.isConnected;
        const busy=a=>['queued','running'].includes(a.job?.phase);
        let revision=0;
        function schedule(delay=3000) {
            clearTimeout(monitorTimer);
            monitorTimer=setTimeout(poll,delay);
        }
        async function poll() {
            if(!current())return;
            if(pending || confirming || document.hidden)return schedule();
            const read=revision;
            try {
                const data=await call('agent-info');
                if(!current() || read!==revision)return;
                if(pending || confirming)return schedule();
                const results=[];
                for(const old of agents.filter(busy)) {
                    const next=data.agents.find(a=>a.id===old.id);
                    const job=next?.job, name=old.id==='claude-code'?'Claude Code':'Codex';
                    if(!job || (old.job.id && old.job.id!==job.id)) {
                        results.push(name+' 任务记录已变化，请核对当前版本。');
                    } else if(!busy(next)) {
                        const version=job.version||next.version;
                        results.push(name+' '+operation(job)+jobText(job)+(job.message?' · '+job.message:'')+
                            (version?' · '+version:''));
                    }
                }
                agents=data.agents;
                render(results);
            } catch(e) {
                if(!current() || read!==revision)return;
                if(!pending)message('暂时无法确认安装或更新结果，正在自动重查。'+e.message);
                schedule();
            }
        }
        async function start(a,mode) {
            const result=await action('agent-cli',{agent:a.id,mode},false);
            if(!current() || !result)return;
            revision++;
            a.job={id:result.job,action:mode,phase:'queued',created:Date.now()/1000};
            render();
            schedule(0);
        }
        function operation(job) {
            return job.action==='install-sdk'?'SDK 安装':job.action==='install'?'CLI 安装':'CLI 更新';
        }
        function render(results=[]) {
            const rows=[], progress=[];
            for(const a of agents) {
                const cc=a.id==='claude-code', name=cc?'Claude Code':'Codex';
                const job=a.job, sdk=job?.action==='install-sdk';
                const elapsed=job?.created?Math.max(0,Math.floor(Date.now()/1000-job.created)):0;
                const state=busy(a)?operation(job)+' · '+jobText(job)+' · 已用 '+elapsed+' 秒':
                    job?.action?operation(job)+jobText(job):jobText(job);
                if(busy(a))progress.push(name+' '+state);
                const cli=control(busy(a)&&!sdk?'执行中…':a.installed?'更新 CLI':'安装 CLI',
                    ()=>start(a,a.installed?'update':'install'),'将更改目标账户的 ' + a.id + ' CLI 安装。');
                cli.disabled=busy(a);
                const version=a.installed?(a.version||job?.version||'已安装，版本未知'):'未安装';
                const diagnostic=cc && (a.diagnostic || (target.id==='local' && !a.ready &&
                    !snapshot.claude_discovery?.ready && snapshot.claude_discovery));
                const reason=diagnostic && (!a.ready || diagnostic.checking) ?
                    [diagnostic.label,diagnostic.message].filter(Boolean).join(' · ') : '';
                rows.push(row(name,version+' · '+(reason || (a.ready?'能力可用':'能力未就绪'))+
                    ' · Skill '+(a.skill?'已接入':'未接入')+
                    (reason && !busy(a) && job?.phase!=='error'?'':' · '+state+(job?.message?' · '+job.message:'')),
                    cli,control('安装 Weviar Skill',()=>action('agent-install',{agent:a.id}))));
                if(cc && a.installed && a.sdk) {
                    const hint=a.sdk.ready?(a.ready?'已验证，可读取原生会话历史。':'SDK 已验证，控制台就绪后可读取原生会话历史。'):a.sdk.installable?
                        '未安装。读取外部会话历史需要 SDK，受管会话仍可使用。':'暂不可用，请检查控制台 Python 和已有的 SDK 目录。';
                    const install=control('下载并安装',()=>start(a,'install-sdk'),
                        '从 PyPI 下载 Claude Agent SDK 及依赖，安装到目标账户的织域专用目录。保留现有 CLI 和全局 Python。');
                    install.disabled=busy(a);
                    const installing=sdk&&busy(a);
                    rows.push(row('Claude Agent SDK',installing?'正在下载和验证，请稍候…':hint,
                        ...(!installing&&a.sdk.installable?[install]:[])));
                }
            }
            panel.replaceChildren(...rows);
            if(progress.length) {
                schedule();
                results.push(progress.join('、')+' · 自动刷新中');
            } else if(agents.some(a=>a.diagnostic?.checking))schedule();
            if(panel.isConnected)message(results.join('。'));
        }
        render();
        return async()=>{
            if(await action('agent-refresh',{},false) && current()){
                revision++;
                schedule(0);
            }
        };
    }
    async function draw(ticket) {
        const body=$m('body');
        if(page==='batch'){drawBatch();return;}
        if(page==='tasks'){
            const panel=el('div','panel'), detail=el('section','project-task-detail');
            body.replaceChildren(detail,panel);
            return monitorCodexTasks(ticket,panel,detail);
        }
        if(page==='node') {
            const s=await call('status');if(ticket!==generation)return;
            label=s.name;
            $m('title').textContent='节点管理 · '+label;
            const name=field('共享名称',s.custom_name);
            const update=s.update||{};
            const blocked=s.copying?'文件复制尚未结束':s.updating?'已有节点操作在执行':s.busy?'接入正在变更':'';
            const restart=control('重启 Weviar',()=>action('restart',{},false),'目标节点服务会重启，连接将短暂中断。');
            const choices=providerChoices(target.id);
            if(!choices.some(p=>p.id===singleProvider)||!supportsUpdate(target.id,'node.update-staged.v1')&&singleProvider!=='direct'){
                singleProvider='direct';singleCatalog=null;
            }
            const member=usesProvider(target,s,singleProvider);
            const alpha=singleCatalog?.latest?.includes('-alpha.');
            const next=member||alpha?selectedVersion(singleCatalog,s):(update.phase==='available'?update.latest:null);
            const install=control((alpha?'安装实验版 ':'安装 ')+next,()=>member?installSingleProvider(target,next,singleProvider):action('update-install',{version:next},false),'目标节点会安装此版本并重启服务。');
            const check=control('检查更新',()=>checkSingleProvider(ticket));
            const alphaInput=alphaField(singleCatalog?.latest);
            const alphaCheck=control('检查实验版',()=>{
                const version=readAlpha(alphaInput);
                if(version)return checkSingleProvider(ticket,version);
            });
            const sourcePicker=supportsUpdate(target.id,'node.update-staged.v1')&&choices.length>1
                ? providerSelect(singleProvider,target.id,value=>{singleProvider=value;singleCatalog=null;draw(ticket).catch(e=>message(e.message));})
                : null;
            restart.disabled=install.disabled=Boolean(blocked);
            check.disabled=Boolean(s.updating);
            const rows=[row('节点账户',s.owner+' · '+s.platform),
                row('设备名称',s.name,name,control('保存名称',()=>action('rename',{name:name.querySelector('input').value}))),
                row('Weviar '+s.version,jobText(update)+(update.message?' · '+update.message:''),
                    ...(sourcePicker?[sourcePicker]:[]), check, ...(next&&!alpha?[install]:[])),
                ...(s.capabilities?.includes('node.update-alpha.v1')?[row('实验版更新',alpha?singleCatalog.latest:'按版本检查',
                    alphaInput,alphaCheck,...(next&&alpha?[install]:[]))]:[]),
                row('节点服务',[s.running?'接入已启用':'接入未启用',blocked].filter(Boolean).join(' · '),restart),
                row('资源采样',s.resources?new Date(s.resources.sampled_at*1000).toLocaleString():'等待采样',
                    control('重新采样',()=>action('resources',{},false)),
                    control('查看设备资源',()=>{dialog.close();selectDevice(target.id);}))];
            for(const job of s.distributions||[]){
                rows.push(row('分发 '+(job.recipient?.device?.slice(0,8)||'')+' · '+job.version,
                    jobText(job)+' · '+job.request_id+(job.message?' · '+job.message:''),
                    ...(job.phase==='unknown'?[control('核实原安装结果',async()=>{
                        try{
                            const confirmed=await call('update-provider-status',{request_id:job.request_id});
                            if(ticket===generation){message(jobText(confirmed)+' · '+(confirmed.message||job.request_id));await draw(ticket);}
                        }catch(error){if(ticket===generation)message(error.message);}
                    })]:[])));
            }
            body.replaceChildren(el('div','panel',...rows));
        } else if(page==='cloud') {
            const data=await call('cloud-summary');if(ticket!==generation)return;
            const remotes=data.remotes||[];
            if(!remotes.length){body.replaceChildren(el('p','quiet','目标节点未配置云盘。'));return;}
            if(!remotes.some(c=>c.name===selectedCloud))selectedCloud=remotes[0].name;
            const choose=create('select');
            for(const c of remotes){const option=create('option',c.name);option.value=c.name;choose.append(option);}
            choose.value=selectedCloud;choose.addEventListener('change',()=>{
                selectedCloud=choose.value;
                body.replaceChildren();
                refresh();
            });
            const c=remotes.find(c=>c.name===selectedCloud);
            const capacity=await call('cloud-capacity',{remote:c.name,refresh:false})
                .catch(e=>({warning:e.message}));
            if(ticket!==generation)return;
            const q=capacity.quota||{};
            const fields=[];
            for(const d of ['upload','download'])for(const [suffix,caption,factor] of [['_day_limit','日额度 GiB',2**30],['_limit','月额度 GiB',2**30],['_rate','限速 MiB/s',2**20]]){
                const key=d+suffix, f=field((d==='upload'?'上传':'下载')+' '+caption,c.policy[key]==null?'':c.policy[key]/factor,'number');
                fields.push({key,f,factor});
            }
            const zone=field('统计时区',c.policy.zone),reset=field('重置时间',c.policy.reset,'time');
            const save=control('保存限制',()=>{
                const policy={zone:zone.querySelector('input').value,reset:reset.querySelector('input').value};
                for(const {key,f,factor} of fields){const i=f.querySelector('input');policy[key]=i.value===''?null:Math.round(i.valueAsNumber*factor);
                    if(policy[key]!==null&&(!Number.isSafeInteger(policy[key])||policy[key]<(key.endsWith('_rate')?1:0))){message('额度或限速无效。');return;}}
                action('cloud-policy',{remote:c.name,policy});
            });
            const detail=cloudDetail();
            updateCloudDetails(detail,c);
            body.replaceChildren(choose,el('div','panel',row(c.name,'总量 '+resourceBytes(q.total)+' · 已用 '+resourceBytes(q.used)+' · 可用 '+resourceBytes(q.free)+(capacity.warning?' · '+capacity.warning:'')),
                row('日 / 月流量','上传 '+resourceBytes(c.usage.upload.today)+' / '+resourceBytes(c.usage.upload.bytes)+' · 下载 '+resourceBytes(c.usage.download.today)+' / '+resourceBytes(c.usage.download.bytes)),
                detail,el('div','management-fields',...fields.map(x=>x.f),zone,reset),el('div','actions',save)));
        } else if(page==='agents') {
            const data=await call('agent-info');if(ticket!==generation)return;
            const agentPanel=el('div','panel');
            const recheck=monitorAgents(ticket,agentPanel,data.agents);
            const taskPanel=data.codex_owner_tasks ? el('div','panel') : null;
            const detail=el('section','project-task-detail');
            body.replaceChildren(el('p','quiet','CLI 在目标账户安装或更新，不自动登录或调用模型。Codex 使用 npm，Claude 使用原生 update。支持原生重启的织域会话会在空闲时尝试切换。可在「运行中的会话」查看实际版本。'),
                agentPanel,control('重新检测能力',recheck),...(taskPanel?[taskPanel,detail]:[]));
            if(taskPanel)await monitorCodexTasks(ticket,taskPanel,detail);
        } else if(page==='environment'||page==='processes') {
            return drawSnapshot(ticket);
        } else if(page==='power') {
            const data=await call('power-info');if(ticket!==generation)return;
            const mac=field('目标 MAC 地址',''),broadcast=field('IPv4 广播地址','255.255.255.255');
            const names={shutdown:'关机',reboot:'重启设备',sleep:'休眠 / 挂起'};
            body.replaceChildren(el('div','panel',row('系统电源','使用目标账户现有系统权限；不会自动提升权限。'+jobText(data.job),
                ...data.supported.map(a=>control(names[a],()=>action('power-action',{action:a},false),'目标设备上的运行任务和连接可能中断。'))),
                row('网络唤醒','由当前在线节点发送 Wake-on-LAN 魔术包到目标所在网络，不保证硬件实际唤醒。',mac,broadcast,
                    control('发送唤醒包',()=>action('power-wake',{mac:mac.querySelector('input').value,broadcast:broadcast.querySelector('input').value},false)))));
        } else if(page==='network') {
            const data=await call('network');if(ticket!==generation)return;
            const peers=data.peers.map(p=>el('tr','',rowCell(p.name),rowCell(p.checking?'探测中':p.online?'最近探测可达':'未连接'),
                rowCell(route(p.route)),rowCell(p.elapsed_ms==null?'未知':p.elapsed_ms+' ms'),rowCell(time(p.checked)),
                rowCell(control('探测',()=>action('network-check',{peer:p.endpoint},false)))));
            body.replaceChildren(el('h3','',data.hostname+' · 网络接口'),create('pre',data.interfaces||'未取得系统网络接口信息','management-log'),
                el('p','quiet','连接耗时包括 SSH 握手及节点状态读取，不是纯网络 RTT。'),
                el('div','panel table-scroll',makeTable(['已知连接','状态','路径','连接耗时','最近探测','操作'],peers)),
                el('h3','','当前文件传输'),...data.transfers.map(t=>row(t.name||t.id,resourceBytes(t.bytes)+' / '+resourceBytes(t.total)+' · '+speedText(t.speed))));
        } else if(page==='config') {
            const data=await call('config');if(ticket!==generation)return;
            const port=field('SSH 接入转发端口',data.port,'number');
            body.replaceChildren(el('div','panel',row('SSH 接入',data.message || (data.running?'接入已启用':'接入未启用'),port,
                control('切换接入端口',()=>action('receiver-port',{port:port.querySelector('input').valueAsNumber},false),'切换 SSH 端口将短暂断开连接。'))),
                el('p','quiet','切换端口会核对 SSH 主机密钥并短暂断开当前连接。'));
        } else if(page==='logs') {
            const controls=el('div','actions');
            const pre=create('pre','','management-log');
            for(const [kind,name] of [['node','节点'],['update','更新'],['receiver','接入'],['connections','连接'],['agent-claude','Claude 更新'],['agent-codex','Codex 更新'],['power','电源']])controls.append(control(name,async()=>{
                const current=generation;setPending(true);try{const r=await call('logs',{kind});if(current===generation)pre.textContent=(r.truncated?'[仅最近内容]\n':'')+(r.text||'暂无日志');}catch(e){if(current===generation)message(e.message);}finally{if(current===generation)setPending(false);}
            }));
            const value=await call('logs',{kind:'node'});if(ticket!==generation)return;
            pre.textContent=value.text||'暂无日志';
            const transfers=await call('transfer-list');if(ticket!==generation)return;
            const select=create('select');const placeholder=create('option','选择传输日志');placeholder.value='';select.append(placeholder);
            for(const job of transfers.jobs||[]){const o=create('option',job.name+' · '+job.phase);o.value=job.id;select.append(o);}
            select.addEventListener('change',async()=>{if(pending||!select.value)return;const current=generation;setPending(true);try{const r=await call('transfer-log',{job:select.value});if(current===generation)pre.textContent=(r.truncated?'[仅最近内容]\n':'')+(r.text||'暂无日志');}catch(e){if(current===generation)message(e.message);}finally{if(current===generation)setPending(false);}});
            body.replaceChildren(controls,select,pre);
        }
    }
    function snapshotKey() {
        return [target.id, target.connection || '', page, page === 'processes' ? processQuery : ''].join('/');
    }
    function renderSnapshot(data) {
        const body=$m('body');
        if(page==='environment') {
            const updated = data.refreshing ? ' · 正在检测版本' : data.sampled_at ? ' · '+time(data.sampled_at) : '';
            body.replaceChildren(el('p','quiet',data.platform+' · '+data.arch+updated),
                makeTable(['工具','状态','版本'],data.tools.map(t=>el('tr','',rowCell(t.name),rowCell(t.installed?'已安装':'未安装'),rowCell(t.version||'未知')))));
        } else {
            if (!body.querySelector('.management-processes')) {
                const search=field('PID / 进程名称',processQuery);
                const apply=()=>{processQuery=search.querySelector('input').value;refresh();};
                search.querySelector('input').addEventListener('keydown',e=>{if(e.key==='Enter'){e.preventDefault();apply();}});
                body.replaceChildren(el('div','actions',search,control('搜索',apply),small('','management-process-count')),
                    el('p','quiet management-process-note'),el('div','panel table-scroll management-processes'));
            }
            body.querySelector('.management-process-count').textContent=data.refreshing
                ? '正在采样 · 共 '+data.total+' 项' : '共 '+data.total+' 项，最多显示 300 项';
            body.querySelector('.management-process-note').textContent=data.cpu_note+' 结束进程可能中断正在执行的任务。';
            body.querySelector('.management-processes').replaceChildren(makeTable(['PID','进程','CPU','内存','操作'],data.processes.map(p=>{
                    const stop=control('结束 '+p.pid+' '+p.name,()=>action('process-terminate',{pid:p.pid,identity:p.identity}),'将结束此进程，未保存的数据可能丢失。');
                    stop.textContent='结束';stop.title='结束 '+p.pid+' '+p.name;
                    stop.disabled=!p.identity||p.pid<=1||p.pid===data.protected_pid;
                    return el('tr','',rowCell(String(p.pid)),rowCell(p.name),rowCell(p.cpu==null?'未知':p.cpu.toFixed(1)+'%'),rowCell(resourceBytes(p.memory)),rowCell(stop));
                })));
        }
    }
    async function drawSnapshot(ticket, force=false) {
        clearTimeout(snapshotTimer);
        const version=++snapshotRead, kind=page, key=snapshotKey(), cached=retained.get(key);
        if(cached && $m('body').children.length===0) renderSnapshot(cached);
        const params=kind==='processes'?{query:processQuery}:{};
        const peer=target.id==='local'?null:findPeer(target.id);
        const supports=target.id==='local'||(peer?.result?.node||peer?.last_node)?.control_version===1;
        const operation=kind==='environment'?(force&&supports?'environment-refresh':'environment'):
            (force&&supports?'process-refresh':'process-list');
        let data;
        try { data=await call(operation,params); }
        catch (error) {
            if(ticket!==generation||key!==snapshotKey()||version!==snapshotRead)return;
            throw error;
        }
        if(ticket!==generation||key!==snapshotKey()||version!==snapshotRead)return;
        if(confirming){snapshotTimer=setTimeout(()=>pollSnapshot(ticket),750);return;}
        const changed=!cached||cached.sampled_at!==data.sampled_at||cached.refreshing!==data.refreshing
            ||(data.sampled_at===undefined&&JSON.stringify(cached)!==JSON.stringify(data));
        retained.set(key,data);
        if(retained.size>24)retained.delete(retained.keys().next().value);
        if(changed)renderSnapshot(data);
        if(data.warning)message(data.warning);
        else if(cached?.warning && $m('message').textContent===cached.warning)message('');
        if(data.refreshing||(supports&&kind==='processes'&&!processQuery)) {
            snapshotTimer=setTimeout(()=>pollSnapshot(ticket),data.refreshing?550:5000);
        }
        return data.warning;
    }
    function pollSnapshot(ticket) {
        if(ticket!==generation||!dialog.open)return;
        if(pending||confirming||document.hidden){snapshotTimer=setTimeout(()=>pollSnapshot(ticket),document.hidden?2500:750);return;}
        drawSnapshot(ticket).catch(error=>{
            if(ticket===generation)message(error.message);
        });
    }
    function batchTargets() {
        return [{id:'local',name:snapshot.local.name||'本机',version:snapshot.local.version},
            ...snapshot.peers.filter(p=>(p.result?.node||p.last_node)?.capabilities?.includes('node.management.v1'))
                .map(p=>({...bindTarget(p.endpoint),name:peerName(p),version:(p.result?.node||p.last_node).version}))];
    }
    function batchVersion(status) {
        if (!batchCatalog?.latest || !status?.version || status.error || status.updating || status.copying || status.busy) return null;
        if (batchCatalog.latest.includes('-alpha.')&&!status.capabilities?.includes('node.update-alpha.v1')) return null;
        return selectedVersion(batchCatalog,status);
    }
    function batchResult(status) {
        if (status?.error || status?.progress) return status.error || status.progress;
        if (!status) return '正在读取';
        if (status.updating) return status.distributions?.some(j=>['queued','downloading','transferring','verifying','installing'].includes(j.phase))?'正在分发安装包':jobText(status.update);
        if (batchVersion(status)) return '有可用更新';
        if (status.copying || status.busy) return '节点有其他操作在进行';
        if (batchCatalog?.latest?.includes('-alpha.')&&!status.capabilities?.includes('node.update-alpha.v1')) return '需先升级到支持实验版的节点';
        if (batchCatalog?.latest && compareVersions(status.version,batchCatalog.latest) >= 0) return '已是最新';
        if (batchCatalog?.latest) return '此平台暂无安装包';
        if (batchCatalog) return 'Weviar 尚无正式发行';
        return '等待检查更新';
    }
    function drawBatch() {
        const rows=batchRows.map(t=>{
            const check=create('input');check.type='checkbox';check.checked=batchSelected.has(t.id);check.disabled=pending;
            check.setAttribute('aria-label','选择 '+t.name);
            check.addEventListener('change',()=>{
                if(check.checked)batchSelected.add(t.id);else batchSelected.delete(t.id);
                install.disabled=pending||!batchRows.some(t=>batchSelected.has(t.id)&&batchVersion(batchStatus.get(t.id)));
            });
            const status=batchStatus.get(t.id);
            const method=usesProvider(t,status,batchProvider)?'成员代下载':'自行下载';
            return el('tr','',rowCell(check),rowCell(t.name),rowCell(status?.version||t.version||'未知'),
                rowCell(batchResult(status)),rowCell(batchVersion(status)?batchVersion(status)+' · '+method:'—'));
        });
        const alpha=batchCatalog?.latest?.includes('-alpha.');
        const install=control(alpha?'安装实验版 '+batchCatalog.latest:'安装所选节点的更新',()=>runBatch('update-install'),'将依次安装所选设备的可用更新，并重启对应的节点服务。');
        install.disabled=pending||!batchRows.some(t=>batchSelected.has(t.id)&&batchVersion(batchStatus.get(t.id)));
        const selection=control(batchSelected.size===batchRows.length?'取消全选':'全选',()=>{
            if(batchSelected.size===batchRows.length)batchSelected.clear();
            else batchRows.forEach(t=>batchSelected.add(t.id));
            drawBatch();
        });
        const provider=providerSelect(batchProvider,null,value=>{batchProvider=value;batchCatalog=null;drawBatch();});
        const alphaInput=alphaField(batchCatalog?.latest);
        const alphaCheck=control('检查实验版',()=>{
            const version=readAlpha(alphaInput);
            if(version)return runBatch('update-check',version);
        });
        $m('body').replaceChildren(
            el('p','quiet',batchCatalog?.latest?(alpha?'Weviar 实验版 ':'Weviar 最新正式版 ')+batchCatalog.latest:'检查更新时统一读取 Weviar 的发行信息。'),
            el('div','actions',provider,selection,control('检查更新',()=>runBatch('update-check')),alphaInput,alphaCheck,install),
            el('div','panel table-scroll',makeTable(['选择','节点','当前版本','状态 / 结果','可用版本'],rows)));
    }
    async function runBatch(op, version) {
        const selected=batchRows.filter(t=>batchSelected.has(t.id));
        const rows=op==='update-install'?selected.filter(t=>batchVersion(batchStatus.get(t.id))):batchRows;
        if(!rows.length)return;
        const ticket=generation, current=()=>ticket===generation&&dialog.open;
        const local=op==='update-install'&&rows.find(t=>t.id==='local');
        const provider=batchProvider;
        const providerTarget=op==='update-install'&&provider!=='direct'&&provider!=='local'&&rows.find(t=>t.id===provider);
        const queue=rows.filter(t=>t!==local&&t!==providerTarget);
        const timeout=300000;
        let unconfirmed=false;
        setPending(true);drawBatch();
        message(op==='update-install'?'正在安装所选节点…':op==='update-check'?'正在检查 Weviar 的发行…':'正在读取节点状态…');
        function save(target,status) {
            if(!current())return;
            batchStatus.set(target.id,status);
            drawBatch();
        }
        async function install(target) {
            const version=batchVersion(batchStatus.get(target.id));
            if(!version)return;
            let status=batchStatus.get(target.id), accepted=false, rejected, idleReads=0;
            if(usesProvider(target,status,provider)){
                const result=await memberInstall(target,version,provider,current,text=>save(target,{...status,progress:text}));
                if(!current())return;
                if(result.complete)save(target,{...status,version,progress:'已更新到 '+version});
                else{
                    if(result.unknown)unconfirmed=true;
                    save(target,{...status,error:result.error});
                }
                return;
            }
            try {
                await callTarget(target,'update-install',{version});
                accepted=true;
                save(target,{...status,progress:'已受理，等待安装进度'});
            } catch(error) {
                rejected=error.message;
                // A dropped response can happen while the destination is switching. Confirm its state before offering any retry.
                save(target,{...status,progress:'等待确认安装是否受理'});
            }
            const deadline=Date.now()+timeout;
            while(current()&&Date.now()<deadline){
                await new Promise(resolve=>setTimeout(resolve,2000));
                if(!current())return;
                try {
                    const next=await callTarget(target,'status');
                    status=next;
                    if(!next.updating&&next.version===version){
                        save(target,{...next,progress:'已更新到 '+version});
                        return;
                    }
                    if(!next.updating&&accepted&&next.update?.phase==='error'){
                        save(target,{...next,error:next.update.message||'安装失败'});
                        return;
                    }
                    if(next.updating||['downloading','switching'].includes(next.update?.phase)){
                        accepted=true;
                        idleReads=0;
                        save(target,{...next,progress:jobText(next.update)});
                    } else if(!accepted&&++idleReads===2) {
                        save(target,{...next,error:rejected});
                        return;
                    }
                } catch(error){
                    idleReads=0;
                    save(target,{...status,progress:'暂时失联，等待节点恢复'});
                    if(target.id==='local')await load().catch(()=>{});
                }
            }
            if(current()){
                unconfirmed=true;
                save(target,{...status,error:'安装结果尚未确认，请刷新状态'});
            }
        }
        async function worker() {
            while (queue.length && current()) {
                const target=queue.shift();
                if(op==='update-install')await install(target);
                else {
                    try {save(target,await callTarget(target,'status'));}
                    catch(error){save(target,{error:error.message});}
                }
            }
        }
        try {
            const workers=Promise.all([worker(),worker(),worker()]);
            if(op==='update-check'){
                batchCatalog=null;
                try {
                    const catalog=await providerCatalog(provider,version);
                    if(current())batchCatalog=catalog;
                }
                catch(error){if(current())message(error.message);}
            }
            await workers;
            // Every consumer, including the controller itself, must finish
            // before the selected remote package provider updates itself.
            if(local&&current()&&!unconfirmed){
                await install(local);
                if(providerTarget&&current()&&!unconfirmed)await load().catch(()=>{});
            }
            if(providerTarget&&current()&&!unconfirmed){
                const rebound=bindTarget(providerTarget.id);
                if(rebound.connection)await install({...providerTarget,...rebound});
                else {unconfirmed=true;save(providerTarget,{...batchStatus.get(providerTarget.id),error:'提供节点连接尚未恢复，请刷新后更新'});}
            }
            if(current()&&unconfirmed&&(local||providerTarget))message('远端安装结果尚未确认，提供节点或当前节点尚未开始更新。');
            else if(current()&&(op!=='update-check'||batchCatalog))message('');
        } finally {
            if(current()){setPending(false);drawBatch();}
        }
    }
    function openBatch(){
        if(!snapshot)return;
        generation++;confirming=false;clearTimeout(monitorTimer);clearTimeout(snapshotTimer);setPending(false);target=null;label='选中的节点';page='batch';
        batchRows=batchTargets();
        batchProvider=supportsUpdate('local','node.update-provider.v1')?'local':'direct';
        batchCatalog=null;
        batchSelected.clear();batchStatus.clear();$m('title').textContent='批量节点更新';
        $m('context').textContent='按节点显示可用版本与安装进度。';nav();dialog.showModal();drawBatch();runBatch('status');
    }
    function open(id, initialPage='node', taskId, notify) {
        projectTask=taskId;
        onTaskComplete=notify ? {id:taskId,notify} : null;
        const peer = id === 'local' ? null : findPeer(id);
        if (!snapshot || (id !== 'local' && !peer)) return;
        target=bindTarget(id);label=id==='local'?(snapshot.local.name || '本机'):peerName(peer);page=initialPage;
        singleProvider=id!=='local'&&supportsUpdate(id,'node.update-staged.v1')&&supportsUpdate('local','node.update-provider.v1')?'local':'direct';
        singleCatalog=null;
        generation++;confirming=false;clearTimeout(monitorTimer);clearTimeout(snapshotTimer);setPending(false);selectedCloud='';processQuery='';
        $m('title').textContent='节点管理 · '+label;$m('context').textContent=id === 'local' ? '本机运行账户' : '管理操作绑定本次设备连接。';
        if (page==='tasks') {
            $m('title').textContent='Codex 派单 · '+label;
            if (taskId) clearTasks();
        }
        $m('body').replaceChildren();nav();dialog.showModal();refresh();
    }
    document.getElementById('manage-device').addEventListener('click',()=>open(layout.selected));
    document.getElementById('manage-batch').addEventListener('click',openBatch);
    $m('close').addEventListener('click',()=>dialog.close());
    dialog.addEventListener('close',()=>{
        // A close notification can arrive after a new management dialog has opened.
        if(dialog.open)return;
        onTaskComplete=null;
        generation++;confirming=false;clearTimeout(monitorTimer);clearTimeout(snapshotTimer);setPending(false);
    });
    document.addEventListener('wevia-connections-invalidated', event => {
        if (!dialog.open || !event.detail.has(target?.id)) return;
        generation++;
        clearTimeout(monitorTimer);
        clearTimeout(snapshotTimer);
        dialog.close();
        show('operation-message', '目标设备连接已变化，请重新选择设备。');
    });
    document.addEventListener('wevia-management-jobs',()=>{
        if(dialog.open&&target?.id==='local'&&['agents','power'].includes(page)&&!pending&&!confirming&&
            !(page==='agents'&&$m('body').querySelector('.project-ticket')))refresh();
    });
    $m('refresh').addEventListener('click',()=>{
        if (pending || confirming) return;
        if (page==='tasks') clearTasks();
        if(['environment','processes'].includes(page)){
            const ticket=generation;
            setPending(true);
            drawSnapshot(ticket,true).catch(error=>{if(ticket===generation)message(error.message);})
                .finally(()=>{if(ticket===generation)setPending(false);});
        }else refresh();
    });
    return {open,readTasks,clearTasks,ticketForm};
})();

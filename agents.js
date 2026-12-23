'use strict';

// 模型名带具体版本。CLI 有时只给 Opus 这样的别名，版本要从它实际指向的模型 ID 里取。
function modelTitle(label, id = '') {
    const wide = /\s*(?:\[1m\]|\(1M context\))/i, big = wide.test(id) || wide.test(label) ? ' 1M' : '';
    const name = String(label || '').replace(wide, '').trim(), ref = String(id).replace(wide, '');
    const found = /claude-(?:(\d)-(\d)-)?([a-z]+)(?:-(\d{1,2})(?!\d)(?:[-.](\d{1,2})(?!\d))?)?/i.exec(ref);
    const full = found ? [found[3][0].toUpperCase() + found[3].slice(1), (found[4] ? [found[4], found[5]] : [found[1], found[2]]).filter(Boolean).join('.')].filter(Boolean).join(' ') : ref.slice(ref.lastIndexOf('/') + 1);
    if (!name || (found && name.toLowerCase() === found[3].toLowerCase())) return {name: full + big, note: ''};
    if (!id || (found && /\d/.test(name))) return {name: name.replace(/^(gpt-[\d.]+)-(?=[a-z])/i, '$1 ') + big, note: ''};
    // 第三方服务把别名指到自己的模型时，写实际的模型，别名放在后面。
    return found ? {name: name + big, note: full} : {name: full + big, note: [ref, full].some(value => value.toLowerCase() === name.toLowerCase()) ? '' : name};
}
function modelVersion(name) {
    const found = /(\d+)(?:\.(\d+))?/.exec(name);
    return found && {family: name.replace(found[0], '').replace(/ 1M$/, '').toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim(), order: Number(found[1]) * 1000 + Number(found[2] || 0)};
}
function modelRows(models, cc) {
    const all = (models || []).map(row => cc
        ? {slug: row.value, resolved: row.resolvedModel || '', ...modelTitle(row.value === 'default' ? '' : row.displayName || row.value, row.resolvedModel), levels: row.supportsEffort === false ? [] : row.supportedEffortLevels || [], usual: ''}
        : {slug: row.slug, resolved: '', ...modelTitle(row.display_name || row.slug), levels: (row.supported_reasoning_levels || []).map(level => level.effort).filter(Boolean), usual: row.default_reasoning_level || ''}).filter(row => row.slug);
    // 几个别名指向同一个模型时合成一行。「默认」也不单独占一行，标在它实际指向的模型上。
    const rows = [];
    for (const row of all.sort((a, b) => (a.slug === 'default') - (b.slug === 'default'))) {
        const same = row.resolved && rows.find(other => other.resolved === row.resolved), preset = row.slug === 'default';
        if (!same) rows[preset ? 'unshift' : 'push']({...row, name: row.name || '默认模型', slugs: [row.slug], preset});
        else {
            same.slugs.push(row.slug);
            same.preset ||= preset;
            same.note = [...new Set([same.note, row.note])].filter(Boolean).join('、');
        }
    }
    // 同一系列里有更新的版本时，旧的收进「旧版本」。
    const versions = rows.map(row => modelVersion(row.name));
    return rows.map((row, i) => ({...row, old: !row.preset && !!versions[i] && versions.some(other => other && (other.family + ' ').startsWith(versions[i].family + ' ') && other.order > versions[i].order)}));
}

// 只保存摘要和请求编号。重新连接会换传输令牌，但不改变结果未知的那次提交的身份。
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

// 两种 Agent 的差异都在这里处理，页面只看到列表、消息和游标。写入不进读取缓存。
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
                throw Error('设备或运行账户已变化，请重新打开这个会话。');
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
    async function history(p,thread,cursor,force) {
        if (!p.cc) return invoke(p,'history',{thread_id:thread.thread_id,cursor,limit:5},force);
        const ref={id:p.project.id,session:thread.thread_id};
        let result=await invoke(p,'messages',{...ref,...cursor},force);
        // 织域启动的会话可能已经收到消息，但还没有记录文件。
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
            if (!result.id || !result.session) throw Error('没有收到会话编号，请更新那台设备的织域。');
            id=result.id;
            opened={session_id:result.session};
            clearAgentReceipt(receipt);
        } else if (!id || p.project.workspace!==workspace) {
            const project=await invoke(p,'register_project',{workspace});
            if (!project.id) throw Error('没有收到目录编号。');
            id=project.id;
        }
        if (!current()) return;
        let thread=p.thread;
        if (thread && p.fork) {
            // 分出的会话先建好，再把消息发给它，原会话不受影响。
            const copy=await invoke(p,'fork',{id,session:thread.thread_id});
            if (!copy.session_id || copy.session_id===thread.thread_id) throw Error('没有分出新会话，消息没有发送。');
            if (!current()) return;
            opened={session_id:copy.session_id};
            thread=null;
        }
        opened ??= thread?.managed ? {session_id:thread.thread_id} : thread
            ? await invoke(p,'resume',{id,session:thread.thread_id}) : await invoke(p,'create',{id});
        if (!opened.session_id || (thread && opened.session_id!==thread.thread_id))
            throw Error('Claude Code 返回的会话与选择不一致。');
        if (!current()) return;
        const ref={id,session:opened.session_id};
        if (Object.keys(settings).length) {
            const applied=await invoke(p,'configure',{...ref,...settings});
            if (!applied.ok) throw Error('那台设备没有确认模型或权限设置，消息没有发送。');
            if (!current()) return;
        }
        p.unconfirmed=ref;
        const result=await invoke(p,files.length?'attach':'send',{...ref,text,message_mode:delivery,
            ...(files.length?{files}:{})});
        if (result.session_id!==ref.session || !result.id) throw Error('没有收到发送结果。');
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
    return {invoke,history,sendClaude,manage,task,clear:cache.clear};
}

function agentProviders(target){
    if(!target.local && !target.connection)return [];
    const result=[];
    if(target.caps.includes('agent.codex.history.v1'))result.push(['codex','Codex']);
    if(target.caps.includes('agent.claude-code.console'))result.push(['claude','Claude Code']);
    return result;
}

// 会话页和中控共用，流式文字也走这里。不解释 HTML，不加载远端图片。
function renderAgentMarkdown(text) {
    const markdown=renderAgentMarkdown.parser ||= window.markdownit({html:false,breaks:true,linkify:true});
    const rules=markdown.renderer.rules, escape=markdown.utils.escapeHtml, links=[];
    rules.image=(tokens,i)=>escape(tokens[i].content || '[图片]');
    // 只有网址能点。指向文件的链接写成文件名，悬停看路径。
    markdown.validateLink=()=>true;
    rules.link_open=(tokens,i,options,env,self)=>{
        let href=tokens[i].attrGet('href')||'';
        const web=/^https?:\/\//i.test(href);
        links.push(web);
        if(web)return self.renderToken(tokens,i,options);
        try{href=decodeURI(href);}catch{ /* 不是编码过的地址，原样显示。 */ }
        return '<span class="path" title="'+escape(href)+'">';
    };
    rules.link_close=()=>links.pop()?'</a>':'</span>';
    const body=document.createElement('div');
    body.className='agent-answer';
    body.innerHTML=markdown.render(text || '');
    for(const a of body.querySelectorAll('a')) { a.target='_blank'; a.rel='noopener noreferrer'; }
    for(const code of body.querySelectorAll('pre>code')){
        const copy=document.createElement('button');
        copy.className='agent-copy';
        copy.type='button';
        copy.textContent='复制';
        copy.onclick=async()=>{
            try{await navigator.clipboard.writeText(code.textContent);copy.textContent='已复制';}
            catch{copy.textContent='复制失败';}
        };
        code.before(copy);
    }
    return body;
}

const waitingPhases=['waiting_input','waiting','attention'], workingPhases=['running','working','starting','stopping','active','inProgress'];
const openTask=job=>['queued','running','waiting_input','unknown'].includes(job?.phase);
// 列表、首页和标题用同一个状态。空闲的会话不标状态，只显示时间。
function sessionState(row){
    const phase=openTask(row.task)?row.task.phase:row.phase||(row.id?'':row.task?.phase);
    if(waitingPhases.includes(phase))return ['等你确认','warn'];
    if(workingPhases.includes(phase))return ['处理中','busy'];
    return {queued:['排队中','none'],unknown:['待核对','warn'],error:['失败','error'],cancelled:['已停止','none']}[phase]||null;
}
const folderName=path=>String(path||'').replace(/[\\/]+$/,'').split(/[\\/]/).pop()||String(path||'');

// 所有设备上的会话。每台设备的每个 Agent 是一个来源，各自读取，先回来的先显示。
// 读不到时保留上次的结果，并写明是哪一台。
function createSessionFeed(client,changed){
    const sources=new Map(), started=new Map();
    let query='', archived=false, groups=[], groupsAt=0, queued=false, searchTimer;
    const millis=value=>typeof value==='number'?(value<1e12?value*1000:value):Date.parse(value)||0;
    function notify(){
        if(queued)return;
        queued=true;
        queueMicrotask(()=>{queued=false;changed();});
    }
    function sync(){
        const reachable=new Set(), known=new Set();
        for(const {id} of deviceRows()){
            const target=agentTarget(id), owner=[id,target.account,...target.identity];
            for(const provider of ['codex','claude'])known.add(JSON.stringify([owner,provider]));
            const providers=agentProviders(target);
            // 只能接任务、读不到历史的旧版设备，仍然列出它的任务。
            if(!providers.some(([name])=>name==='codex') && target.caps.includes('agent.codex.owned.v1') && (target.local||target.connection))
                providers.push(['codex','Codex',true]);
            for(const [provider,label,tasksOnly] of providers){
                const identity=JSON.stringify([owner,provider]), old=sources.get(identity);
                reachable.add(identity);
                if(old && old.target.connection===target.connection && old.tasksOnly===!!tasksOnly){old.target=target;old.offline=false;continue;}
                sources.set(identity,{identity,owner,target,provider,label,tasksOnly:!!tasksOnly,cc:provider==='claude',account:target.account||undefined,
                    parts:old?.parts||new Map(),tasks:old?.tasks||[],found:null,cursor:null,error:'',at:0,version:(old?.version||0)+1,loading:false,offline:false});
            }
        }
        for(const [identity,source] of sources){
            if(!known.has(identity))sources.delete(identity);
            else if(!reachable.has(identity)){source.offline=true;source.loading=false;source.version++;}
        }
    }
    const codexRow=thread=>({id:thread.thread_id,title:thread.title,workspace:thread.workspace,time:millis(thread.updated_at),phase:thread.status,model:thread.model});
    const claudeRow=(session,project)=>({id:session.session_id,title:session.title||session.summary||session.first_prompt,workspace:project.workspace,time:millis(session.last_modified),
        phase:session.phase,managed:!!session.route_id,project:{id:project.id,workspace:project.workspace},text:[session.summary,session.first_prompt]});
    async function readClaude(source,force,current){
        const result=await client.invoke(source,'projects',{},force);
        if(!current())return;
        source.account=result.owner_account;
        const projects=[...result.projects].sort((a,b)=>Number(b.id===result.selected)-Number(a.id===result.selected));
        for(const key of source.parts.keys())if(!projects.some(project=>project.id===key))source.parts.delete(key);
        source.projects=projects;
        let failure;
        // 每台设备同时只读两个目录，读完一个就显示一个。
        const queue=[...projects];
        await Promise.all([1,2].map(async()=>{
            while(queue.length && current()){
                const project=queue.shift();
                try{
                    const page=await client.invoke(source,'sessions',{id:project.id,refresh:force},force);
                    if(!current())return;
                    source.parts.set(project.id,page.sessions.map(row=>claudeRow(row,project)));
                    notify();
                }catch(error){failure??=error;}
            }
        }));
        if(failure)throw failure;
    }
    async function readCodex(source,force,current){
        const reads=[client.invoke(source,'sessions',{query:'',archived:false,cursor:undefined},force).then(result=>{
            if(!current())return;
            source.account=result.owner_account;
            source.cursor=result.next_cursor;
            source.parts.set('threads',result.sessions.map(codexRow));
            notify();
        })];
        if(archived)reads.push(client.invoke(source,'sessions',{query:'',archived:true,cursor:undefined},force).then(result=>{
            if(current())source.parts.set('archived',result.sessions.map(row=>({...codexRow(row),archived:true})));
        }));
        else source.parts.delete('archived');
        await Promise.all(reads);
    }
    async function readTasks(source,force,current){
        if(!source.target.caps.includes('agent.codex.owned.v1'))return;
        const result=await nodeManagement.readTasks({id:source.target.device,connection:source.target.connection},null,force);
        if(!current())return;
        source.tasks=result.jobs||[];
        notify();
    }
    async function read(source,force){
        const version=++source.version, current=()=>sources.get(source.identity)===source && source.version===version;
        source.loading=true;
        notify();
        const results=await Promise.allSettled(source.cc?[readClaude(source,force,current)]:
            [readTasks(source,force,current),...(source.tasksOnly?[]:[readCodex(source,force,current)])]);
        if(!current())return;
        source.loading=false;
        source.at=Date.now();
        source.error=results.find(result=>result.status==='rejected')?.reason.message||'';
        notify();
    }
    function refresh(force=false,device){
        sync();
        for(const source of sources.values()){
            if(source.offline || (device && source.target.device!==device))continue;
            if(force || (!source.loading && Date.now()-source.at>(source.error?30000:15000)))read(source,force);
        }
        notify();
    }
    // 首页只关心正在做的和等人处理的：Codex 看任务，Claude Code 看会话状态。
    function refreshActive(){
        sync();
        for(const source of sources.values()){
            if(source.offline || source.loading)continue;
            if(source.cc){ if(Date.now()-source.at>20000)read(source,false); }
            else readTasks(source,false,()=>sources.get(source.identity)===source).catch(()=>{ /* 打开会话页时会写明读不到。 */ });
        }
    }
    function search(text){
        query=text.trim();
        clearTimeout(searchTimer);
        for(const source of sources.values())if(source.found?.query!==query)source.found=null;
        notify();
        if(!query)return;
        // 先在已读到的会话里筛选，再请各台设备查正文。
        searchTimer=setTimeout(()=>{
            const text=query;
            for(const source of sources.values()){
                if(source.cc || source.tasksOnly || source.offline)continue;
                source.searching=true;
                client.invoke(source,'sessions',{query:text,archived,cursor:undefined}).then(result=>{
                    if(query===text)source.found={query:text,rows:result.sessions.map(codexRow)};
                }).catch(error=>{if(query===text)source.error=error.message;}).finally(()=>{source.searching=false;notify();});
            }
            notify();
        },350);
    }
    async function more(){
        await Promise.allSettled([...sources.values()].filter(source=>source.cursor && !source.offline).map(async source=>{
            const cursor=source.cursor, version=source.version;
            const result=await client.invoke(source,'sessions',{query:'',archived:false,cursor});
            if(source.version!==version || source.cursor!==cursor)return;
            const seen=new Set(source.parts.get('threads').map(row=>row.id));
            source.parts.set('threads',[...source.parts.get('threads'),...result.sessions.map(codexRow).filter(row=>!seen.has(row.id))]);
            source.cursor=result.next_cursor;
        }));
        notify();
    }
    function rows(){
        const out=new Map(), text=query.toLowerCase();
        for(const source of sources.values()){
            const {device}=source.target, prefix=device+'/'+source.provider+'/';
            const add=row=>{
                const key=prefix+(row.id||'task/'+row.task.id);
                if(!out.has(key))out.set(key,{...row,key,device,provider:source.provider,label:source.label,offline:source.offline});
            };
            const match=row=>!text || [row.title,row.workspace,row.id,deviceName(device),source.label,...(row.text||[])].some(value=>typeof value==='string' && value.toLowerCase().includes(text));
            const base=[...source.parts.values()].flat(), oldest=Math.min(...(source.parts.get('threads')||[]).map(row=>row.time));
            if(text && source.found?.query===query)source.found.rows.forEach(add);
            base.filter(match).forEach(add);
            for(const job of source.tasks){
                const row=out.get(prefix+(job.codex_session_id||'task/'+job.id)), time=millis(job.updated_at||job.created_at);
                if(row){ if(!row.task || openTask(job))row.task=job; continue; }
                // 更早的已结束任务等翻到那一页再显示，免得没有标题。
                if(base.some(item=>item.id===job.codex_session_id) || (!openTask(job) && source.cursor && time<oldest))continue;
                const path=job.cwd||job.workspace, item={id:job.codex_session_id||'',title:job.title||started.get(job.id)||folderName(path)+' 里的任务',workspace:path,time,task:job};
                if(match(item))add(item);
            }
        }
        return [...out.values()].sort((a,b)=>b.time-a.time||a.key.localeCompare(b.key));
    }
    async function loadGroups(force=false){
        if(!force && Date.now()-groupsAt<30000)return groups;
        groupsAt=Date.now();
        try{
            groups=await projectView.agentDirectories(agentTarget(LOCAL),()=>true,null,force);
            notify();
        }catch{ /* 没有加入织域或读不到时，只是不显示项目。 */ }
        return groups;
    }
    function projectOf(device,path){
        for(const group of groups)for(const dir of group.directories)
            if(dir.deviceId===device && dir.project.working_directory===path)return {name:group.name,target:dir.target,binding:{name:group.name,directories:group.directories,project:dir.project}};
        return null;
    }
    function status(){
        const list=[...sources.values()], several=source=>list.filter(other=>other.target.device===source.target.device).length>1;
        const name=source=>deviceName(source.target.device)+(several(source)?' 的 '+source.label:'');
        return {loading:list.filter(source=>source.loading||source.searching).map(name),failed:list.filter(source=>source.error&&!source.loading).map(source=>({name:name(source),device:deviceName(source.target.device),label:several(source)?source.label:'',error:source.error})),
            more:!query && list.some(source=>source.cursor&&!source.offline),any:list.length>0,ready:list.some(source=>source.at)};
    }
    return {sync,refresh,refreshActive,search,more,rows,status,loadGroups,projectOf,started,
        setArchived(value){archived=value;for(const source of sources.values())source.parts.delete('archived');refresh(true);},
        groups:()=>groups,source:(device,provider)=>[...sources.values()].find(source=>source.target.device===device&&source.provider===provider),
        sources:()=>[...sources.values()],find:key=>rows().find(row=>row.key===key)};
}

// 每个目录记住上次用的 Agent、模型、强度和权限，新建页据此给出最近的组合。
const agentRecents=(()=>{
    const KEY='weviar.sessions.recent';
    function all(){
        try{const list=JSON.parse(localStorage.getItem(KEY));return Array.isArray(list)?list.filter(row=>row?.device&&row.path&&row.provider):[];}catch{return [];}
    }
    const same=(a,b)=>a.device===b.device && a.path===b.path && (a.project_id||'')===(b.project_id||'');
    function save(row){
        const list=[{...row,at:Date.now()},...all().filter(old=>!(same(old,row) && old.provider===row.provider))].slice(0,16);
        try{localStorage.setItem(KEY,JSON.stringify(list));}catch{ /* 隐私模式下只在这次打开期间有效。 */ }
    }
    return {all,save,find:place=>all().find(row=>same(row,place))};
})();

function createAgentPage(request){
    const ui=name=>document.getElementById('agents-'+name);
    const {make,icon,state:badge}=WeviarUI;
    const client=agentSessionClient(request), feed=createSessionFeed(client,()=>{drawList();resolveVisit();settlePlace();drawNew();homePage()?.refresh();});
    const names={codex:'Codex',claude:'Claude Code'};
    let page=null, shown=false, submitting=false, suspended=null, wake=null, leftAt=0, wanted=null, listAt=0;
    const note=(text,error=false)=>{
        setText('agents-status',text||'');
        ui('status').hidden=!text;
        ui('status').classList.toggle('near',error);
    };

    /* 草稿按会话保存在本机，关掉页面再打开还在。附件只在这次打开期间保留。 */
    const DRAFTS='weviar.sessions.drafts', files=new Map();
    const drafts=(()=>{try{return new Map(JSON.parse(localStorage.getItem(DRAFTS))||[]);}catch{return new Map();}})();
    const draftKey=p=>p.thread?[p.target.device,p.provider,p.thread.thread_id].join('/'):'new';
    function remember(){
        if(!page)return;
        const key=draftKey(page), text=ui('prompt').value;
        drafts.delete(key);
        if(text.trim())drafts.set(key,text.slice(0,32000));
        while(drafts.size>40)drafts.delete(drafts.keys().next().value);
        if(page.files.length)files.set(key,page.files);else files.delete(key);
        try{localStorage.setItem(DRAFTS,JSON.stringify([...drafts]));}catch{ /* 存不下时仍保留在当前页面里。 */ }
    }
    function forget(p){const key=draftKey(p);drafts.delete(key);files.delete(key);p.files=[];ui('prompt').value='';remember();}

    /* 当前会话。一次选择对应一个对象，切换后旧对象的迟到结果都会被丢弃。 */
    function conversation(target,provider){
        const caps=target.caps, cc=provider==='claude';
        return {target,provider,cc,label:names[provider]||'',owner:[target.device,target.account,...target.identity],account:target.account||undefined,
            canSend:cc || !!provider && caps.includes('agent.codex.delegate') && caps.includes('terminal.background.v1'),
            panel:caps.includes('agent.panel.v1'),enhanced:cc && caps.includes('agent.claude.panel.v1'),
            thread:null,project:null,binding:null,dir:'',task:null,fork:false,files:[],models:[],commands:[],model:'',effort:'',perm:'',
            ready:true,reading:false,active:false,before:null,tail:null,git:null,readSeq:0,modelSeq:0,followSeq:0};
    }
    const current=p=>page===p;
    const reachable=target=>target.local || !!target.connection;
    function leave(){
        if(!page)return;
        remember();
        stopFollowing();
        clearTimeout(page.modelTimer);
        tools.close();
        page=null;
    }
    const address=p=>p.thread?[p.target.device,p.provider,p.thread.thread_id]:p.task?[p.target.device,'task',p.task]:['new',p.target.device];

    function open(row,{keepAddress=false}={}){
        leave();
        const target=agentTarget(row.device), p=page=conversation(target,row.provider);
        p.dir=row.workspace||'';
        p.project=row.project||null;
        p.binding=row.binding||null;
        p.time=row.time;
        if(row.id)p.thread={thread_id:row.id,title:row.title||'',workspace:row.workspace||'',managed:!!row.managed,phase:row.phase};
        if(row.task)p.task=row.task.id;
        p.title=row.title||'';
        p.ready=false;
        p.files=files.get(draftKey(p))||[];
        ui('prompt').value=drafts.get(draftKey(p))||'';
        ui('items').replaceChildren();
        if(!keepAddress)trail(AGENTS,address(p));
        tools.reset(p);
        layoutPage();
        ui('log').scrollTop=0;
        if(!reachable(target) || row.offline || (!target.local && deviceState(target.device).offline))return unreachable(p);
        if(p.thread)read(p);
        if(p.thread && p.enhanced && p.thread.managed)follow(p);
        if(openTask(row.task) || (row.task && !p.thread))followTask(p,row.task.id);
        scheduleModels(p);
        inspectGit(p);
    }
    function unreachable(p){
        p.offline=true;
        note(deviceName(p.target.device)+' 现在连不上，恢复连接后才能查看和继续这个会话。',true);
        controls();
    }
    // 成员连接换了代次后，用新连接重新打开同一个会话。没发送的内容不受影响。
    function reopen(){
        const p=page;
        if(!p || submitting)return;
        const target=agentTarget(p.target.device);
        if(!devices.has(p.target.device) && !p.target.local){leave();trail(AGENTS,[],true);return layoutPage();}
        if(!reachable(target))return unreachable(p);
        if(p.thread || p.task)open({device:p.target.device,provider:p.provider,id:p.thread?.thread_id||'',title:p.title,workspace:p.dir,project:p.project,binding:p.binding,
            managed:p.thread?.managed,task:p.task&&p.active?{id:p.task,phase:'running'}:null},{keepAddress:true});
        else choosePlace({device:p.target.device,path:p.dir,binding:p.binding},p);
    }

    /* 新建：在哪做、谁来做、能做什么 */
    function start({device,path,binding,provider,model,modelName,effort,perm,text,project_id,directory_id}={}){
        leave();
        let place=path?{device:device||LOCAL,path,binding,project_id,directory_id}:null;
        if(!place)place=agentRecents.all().find(row=>(!device||row.device===device) && usable(row)) || places().find(row=>(!device||row.device===device) && row.usable) || {device:device||LOCAL,path:''};
        choosePlace(place,null,{provider,model,modelName,effort,perm});
        ui('prompt').value=text??drafts.get('new')??'';
        page.files=files.get('new')||[];
        ui('items').replaceChildren();
        tools.reset(page);
        trail(AGENTS,address(page));
        layoutPage();
        feed.loadGroups();
    }
    // 第一次使用还没有记录时，等列表读到后填上最近用过的目录。用户自己选过就不再改。
    function settlePlace(){
        const p=page;
        if(!p || p.thread || p.task || p.dir || submitting)return;
        const row=places().find(row=>row.device===p.target.device && row.usable && row.last)||places().find(row=>row.device===p.target.device && row.usable);
        if(row)choosePlace(row,p);
    }
    const usable=row=>{const target=(row.device===LOCAL||devices.has(row.device))&&agentTarget(row.device);return !!target && reachable(target) && !(!target.local && deviceState(row.device).offline) && agentProviders(target).length>0;};
    // 登记过的项目目录换过成员代次时，要按现在的登记重新核对，不能沿用旧绑定。
    function bindingOf(place){
        if(place.binding)return place.binding;
        if(!place.project_id)return null;
        for(const group of feed.groups())for(const dir of group.directories)
            if(dir.deviceId===place.device && dir.target && dir.project.project_id===place.project_id && dir.project.directory_id===place.directory_id && dir.project.working_directory===place.path)
                return {name:group.name,directories:group.directories,project:dir.project};
        return null;
    }
    function choosePlace(place,from=page,want={}){
        const target=agentTarget(place.device), available=agentProviders(target), binding=bindingOf(place);
        const last=agentRecents.find({...place,project_id:binding?.project.project_id||place.project_id});
        const provider=[want.provider,place.provider,from?.provider,last?.provider,available[0]?.[0]].find(id=>available.some(([name])=>name===id))||'';
        const sameAgent=last?.provider===provider?last:from?.provider===provider?from:null;
        const p=conversation(target,provider);
        Object.assign(p,{dir:place.path||'',binding,files:from?.files||[],model:want.model??sameAgent?.model??'',modelName:want.modelName??sameAgent?.modelName??'',effort:want.effort??sameAgent?.effort??'',
            perm:want.perm??sameAgent?.perm??(provider==='codex'?'auto':'')});
        if(p.cc)p.project=feed.source(place.device,'claude')?.projects?.find(row=>row.workspace===p.dir)||null;
        if(from){stopFollowing();clearTimeout(from.modelTimer);}
        page=p;
        controls();
        scheduleModels(p);
        inspectGit(p);
        return p;
    }
    // 选目录时能看到的地方：最近用过的、织域项目里登记的，以及各台设备上有过会话的目录。
    function places(){
        const out=new Map();
        const add=(row)=>{
            const key=[row.device,row.path,row.project_id||''].join('\n'), old=out.get(key);
            if(old){old.last=Math.max(old.last||0,row.last||0);return;}
            out.set(key,{...row,key,usable:usable(row)});
        };
        for(const row of agentRecents.all())add({device:row.device,path:row.path,project_id:row.project_id||'',directory_id:row.directory_id,name:row.name||folderName(row.path),project:row.project_id?row.name:'',last:row.at,provider:row.provider});
        for(const group of feed.groups())for(const dir of group.directories)
            add({device:dir.deviceId,path:dir.project.working_directory,project_id:dir.project.project_id,directory_id:dir.project.directory_id,name:group.name,project:group.name,
                binding:dir.target?{name:group.name,directories:group.directories,project:dir.project}:null,blocked:!dir.target});
        for(const source of feed.sources())for(const row of [...source.parts.values()].flat())
            if(row.workspace)add({device:source.target.device,path:row.workspace,name:folderName(row.workspace),project:'',last:row.time});
        for(const source of feed.sources())for(const project of source.projects||[])add({device:source.target.device,path:project.workspace,name:folderName(project.workspace),project:'',last:0});
        return [...out.values()].map(row=>row.blocked?{...row,usable:false}:row).sort((a,b)=>(b.last||0)-(a.last||0));
    }

    /* Codex 要在没有 Git 记录的目录里工作时，先说明改动撤不回来。 */
    const bareAccepted=new Set();
    const bareKey=p=>p.target.device+'\n'+p.dir;
    const bare=p=>!p.cc && !!p.provider && !p.binding && p.git?.git===false && !bareAccepted.has(bareKey(p));
    async function inspectGit(p){
        if(!p.panel || !p.dir || p.git)return;
        const dir=p.dir;
        try{
            const data=await client.manage(p,'agent-workspace',{workspace:dir,view:'summary'});
            if(!current(p) || p.dir!==dir)return;
            p.git=data;
            layoutPage();
            tools.work(p);
        }catch{ /* 目录还不存在或设备较旧时，提交后由那台设备说明。 */ }
    }

    /* 界面 */
    function layoutPage(){
        const p=page, thread=!!p && !!(p.thread||p.task);
        ui('empty').hidden=!!p || !!wanted;
        ui('opening').hidden=!!p || !wanted;
        ui('fresh').hidden=!p || thread;
        ui('talk').hidden=!thread;
        ui('view').toggleAttribute('data-detail',!!p);
        const box=ui(thread?'box':'fresh-box');
        if(p && ui('composer').parentNode!==box)box.append(ui('composer'));
        if(p){
            setText('agents-subject',p.title||p.thread?.title||(p.thread?'没有标题的会话':folderName(p.dir)+' 里的任务'));
            const origin=homePage()?.origin?.(p.task), project=p.binding?.name||feed.projectOf(p.target.device,p.dir)?.name;
            const branch=p.git?.branch||'';
            updateList('agents-mark',p.provider,()=>p.provider?[agentMark(p.provider),create('span',p.label,'sr')]:[]);
            ui('mark').title=p.label;
            updateList('agents-where',[p.target.device,deviceName(p.target.device),p.dir,project,branch,origin],()=>[deviceTag(p.target.device),
                p.dir?Object.assign(make('span','where-at',icon('folder'),create('span',project||folderName(p.dir),'cut')),{title:p.dir}):null,
                branch?make('span','where-at',icon('branch'),create('span',branch,'cut')):null,origin?link('#/run/'+origin,'link','由中控发起'):null]);
        }
        controls();
        markList();
        drawNew();
    }
    function controls(){
        const p=page;
        if(!p)return;
        const fresh=!p.thread&&!p.task, waiting=!!p.pending;
        const stuck=!p.provider?'这台设备上还不能用 Codex 或 Claude Code':p.offline?'这台设备现在连不上':!p.canSend?'这台设备上的 '+p.label+' 只能查看历史':
            !p.cc && (p.active||p.running)?'这一轮做完后可以继续':'';
        const ways=(tools.can.mention(p)?'@ 引用文件，':'')+'/ 选择命令';
        const placeholder=stuck||(fresh?'描述要做的事。'+ways:p.fork?'新会话会带上到这里为止的内容':p.active&&p.cc?'可以先排队，也可以立即引导正在做的事':'继续这个会话。'+ways);
        if(ui('prompt').placeholder!==placeholder)ui('prompt').placeholder=placeholder;
        ui('prompt').disabled=!!stuck || submitting;
        const blocked=!!stuck || submitting || (!fresh && (!p.ready||p.reading)) || !p.dir || bare(p);
        ui('send').disabled=blocked;
        const how=submitting?'正在发送…':p.cc&&p.active?'排队发送':'发送';
        setText('agents-send-text',how);
        ui('send').title=how;
        ui('steer').disabled=blocked;
        ui('add').disabled=!!stuck || submitting;
        ui('file').accept=p.cc?'':'image/png,image/webp,image/jpeg';
        ui('stop').disabled=submitting || !!p.cancelling;
        drawSend(p);
        ui('bare').hidden=!bare(p);
        for(const name of ['place','who','can'])ui(name).disabled=submitting;
        // 新建时下面一行写在哪做，已有会话的设备和目录在标题里。
        ui('under').hidden=!fresh;
        ui('delegate').hidden=!WeviarUI.assistantReady();
        const project=p.binding?.name||feed.projectOf(p.target.device,p.dir)?.name, branch=p.git?.branch||'';
        updateList('agents-place',[p.target.device,deviceName(p.target.device),p.dir,p.binding?.name],()=>p.dir?[deviceTag(p.target.device),icon('folder'),create('b',p.binding?.name||folderName(p.dir),'cut')]:[icon('folder'),create('span','选择目录')]);
        ui('place').title=p.dir||'';
        ui('place').setAttribute('aria-label','在哪做：'+(p.dir?deviceName(p.target.device)+' 的 '+p.dir:'还没有选'));
        updateList('agents-branch',branch,()=>branch?[icon('branch'),create('span',branch,'cut')]:[]);
        const now=modelNow(p), effort=effortNow(p), name=now?.name||(p.thread||p.task?'沿用原来的模型':p.loadingModels?'正在读取模型':'默认模型'), level=effortNames[effort]||effort;
        updateList('agents-who',[p.provider,name,level],()=>p.provider?[agentMark(p.provider),create('b',name,'cut'),level?create('span',level):null]:[create('span','选择 Agent')]);
        ui('who').title=[p.label,name,level&&'思考强度'+level].filter(Boolean).join('，');
        ui('who').setAttribute('aria-label','模型和思考强度：'+ui('who').title);
        const perm=permOption(permNow(p),p.cc)||{name:'默认权限',hint:'按这台设备上 Claude Code 的设置',icon:'lock'};
        updateList('agents-can',[perm.name],()=>[icon(perm.icon),create('span',perm.name)]);
        ui('can').title=perm.hint;
        ui('can').setAttribute('aria-label','权限：'+perm.name);
        ui('can').hidden=!p.provider || (p.cc && !p.enhanced);
        tools.meter(p);
        drawOptions(p);
        // 标题栏
        const state=p.pending?['等你确认','warn']:p.active||p.running?['处理中','busy']:p.offline?['离线','none']:p.outcome||null;
        updateList('agents-phase',state,()=>state?[badge(...state)]:[]);
        ui('rename').hidden=ui('console').hidden=ui('end').hidden=!p.cc;
        ui('rename').disabled=ui('end').disabled=!p.thread || !p.project || p.offline;
        ui('console').disabled=!canOpenClaude(findPeer(p.target.device),p.target.local);
        ui('fork').disabled=!p.thread || !p.canSend || p.offline || p.fork;
        ui('reload').disabled=p.reading || submitting || p.offline;
        ui('browse').disabled=ui('shell').disabled=!p.dir || p.offline;
        ui('hand').hidden=!WeviarUI.assistantReady();
        ui('older').hidden=!p.before;
        ui('older').disabled=p.reading || submitting;
    }
    // 正在做事又没写内容时，发送的位置换成停止。
    function drawSend(p){
        const empty=!ui('prompt').value.trim() && !p.files.length, busy=(p.active||p.running) && (p.cc||!!p.task);
        ui('stop').hidden=!busy;
        ui('send').hidden=busy && empty;
        ui('send').toggleAttribute('data-empty',empty);
        ui('steer').hidden=!(p.cc && p.active && !p.pending) || empty;
    }
    function drawOptions(p){
        const tags=[];
        if(p.fork)tags.push(['分出新会话',()=>{p.fork=false;controls();}]);
        if(p.queued)tags.push(['已排队 '+p.queued+' 条']);
        updateList('agents-options',[p.thread?.thread_id,tags.map(([text])=>text)],()=>tags.map(([text,drop])=>{
            const tag=make('span','tag',text);
            if(drop){const x=button('',drop);x.append(icon('x'));x.setAttribute('aria-label','取消'+text);tag.append(x);}
            else tag.style.paddingRight='10px';
            return tag;
        }));
        ui('options').hidden=!tags.length;
    }
    // 现在会用哪个模型：选过的，其次是会话正在用的，新会话用这台设备的默认模型。
    const inUse=(p,row)=>!!p.currentModel && (row.slugs.includes(p.currentModel) || row.resolved===p.currentModel);
    function modelNow(p){
        const outside=(slug,name)=>({slug,slugs:[slug],name,note:'',resolved:slug,levels:shared(p),usual:''});
        if(p.model)return p.models.find(row=>row.slugs.includes(p.model))||outside(p.model,p.modelName||modelTitle('',p.model).name);
        if(p.currentModel)return p.models.find(row=>inUse(p,row))||outside(p.currentModel,modelTitle('',p.currentModel).name);
        return p.thread||p.task?null:p.models.find(row=>row.preset)||null;
    }
    // 不知道具体是哪个模型时，只列各个模型都支持的强度。
    function shared(p){
        const lists=p.models.map(row=>row.levels).filter(levels=>levels.length);
        return (lists[0]||[]).filter(level=>lists.every(levels=>levels.includes(level)));
    }
    // 强度同理。default 表示要改回默认，发送时明确告诉执行端。
    function effortNow(p){
        if(p.effort && !p.effortFixed)return p.effort==='default'?'':p.effort;
        const levels=modelNow(p)?.levels;
        return p.currentEffort && (!levels || levels.includes(p.currentEffort))?p.currentEffort:'';
    }
    // 新建页的最近组合。点一下就把目录、模型和权限都填好。
    function drawNew(){
        if(!page || page.thread || page.task || ui('fresh').hidden)return;
        const place=page.binding?.name||folderName(page.dir);
        updateList('agents-fresh-title',place,()=>place?['要在 ',create('b',place),' 里做什么？']:['先选一个目录']);
        const list=agentRecents.all().slice(0,5).map(row=>({...row,usable:usable(row)&&(!row.project_id||!!bindingOf(row))}));
        ui('recent').hidden=!list.length;
        updateList('agents-recent-list',list.map(row=>[row.device,deviceName(row.device),row.path,row.name,row.provider,row.modelName,row.effort,row.perm,row.usable,WeviarUI.when(row.at)]),()=>list.map(row=>{
            const item=button('',()=>{choosePlace(row,page,row);ui('prompt').focus();},'opt recent');
            item.disabled=!row.usable;
            item.title=row.path;
            item.append(agentMark(row.provider),create('span',row.name||folderName(row.path),'cut'),deviceTag(row.device),
                create('span',[row.modelName||names[row.provider],effortNames[row.effort]||'',permOption(row.perm,row.provider==='claude')?.name||''].filter(Boolean).join('，'),'meta cut'),
                create('span',row.usable?WeviarUI.when(row.at):'现在用不了','meta'));
            return item;
        }));
    }

    /* 列表 */
    const VIEW='weviar.sessions.view', view={state:'',by:'time',devices:new Set(),agents:new Set(),archived:false};
    try{const saved=JSON.parse(localStorage.getItem(VIEW));if(['time','project','device'].includes(saved?.by))view.by=saved.by;}catch{ /* 用默认分组。 */ }
    const items=new Map();
    function dayGroup(time){
        const start=new Date();start.setHours(0,0,0,0);
        const days=Math.ceil((start.getTime()-time)/86400000);
        return days<=0?'今天':days===1?'昨天':days<7?'7 天内':days<30?'30 天内':'更早';
    }
    function drawList(){
        if(!shown)return;
        const all=feed.rows(), kind=row=>({warn:'wait',busy:'busy'})[sessionState(row)?.[1]]||'';
        const picked=all.filter(row=>(!view.devices.size||view.devices.has(row.device)) && (!view.agents.size||view.agents.has(row.provider)));
        for(const control of ui('states').children){
            const {state}=control.dataset, count=state?picked.filter(row=>kind(row)===state).length:0;
            control.setAttribute('aria-pressed',String(state===view.state));
            const text={'':'全部',wait:'等你确认',busy:'处理中'}[state]+(count?' '+count:'');
            if(control.textContent!==text)control.textContent=text;
        }
        const rows=picked.filter(row=>!view.state||kind(row)===view.state), groups=new Map();
        const label=view.by==='device'?row=>deviceName(row.device):view.by==='project'?row=>feed.projectOf(row.device,row.workspace)?.name||'没有关联项目':row=>dayGroup(row.time);
        for(const row of rows){const key=label(row);if(!groups.has(key))groups.set(key,[]);groups.get(key).push(row);}
        const nodes=[], used=new Set();
        for(const [name,list] of groups){
            used.add('g/'+name);
            nodes.push(keep('g/'+name,name,()=>create('p','','group'),node=>{node.textContent=name;}));
            for(const row of list){
                const state=sessionState(row), project=feed.projectOf(row.device,row.workspace)?.name, place=project||folderName(row.workspace), when=WeviarUI.when(row.time);
                used.add(row.key);
                nodes.push(keep(row.key,JSON.stringify([row.title,row.label,place,state,when,deviceName(row.device),row.offline,row.id]),()=>link('','item'),node=>{
                    node.href='#/sessions/'+[row.device,...(row.id?[row.provider,row.id]:['task',row.task.id])].map(encodeURIComponent).join('/');
                    node.dataset.key=row.key;
                    node.title=[row.title,deviceName(row.device),row.workspace].filter(Boolean).join('\n');
                    node.replaceChildren(WeviarUI.thread(colorKey(row.device)),make('span','cut',create('b',row.title||'没有标题的会话'),create('br'),make('span','meta item-at',agentMark(row.provider),create('span',row.label+'，','sr'),place)),
                        state?badge(...state):create('span',row.offline?'离线':when,'meta'));
                }));
            }
        }
        for(const key of items.keys())if(!used.has(key))items.delete(key);
        const list=ui('list');
        nodes.forEach((node,i)=>{if(list.children[i]!==node)list.insertBefore(node,list.children[i]||null);});
        while(list.children.length>nodes.length)list.lastElementChild.remove();
        const status=feed.status(), lines=[];
        if(status.loading.length)lines.push('正在读取 '+[...new Set(status.loading)].join('、')+'…');
        // 同一种 Agent 的几台设备合在一起写。
        const failed=new Map();
        for(const {device,label} of status.failed)failed.set(label,[...(failed.get(label)||[]),device]);
        if(failed.size)lines.push('没有读到 '+[...failed].map(([label,names])=>names.join('、')+(label?' 的 '+label:'')).join('，以及 ')+(rows.length?'，下面是上次的结果。':'。'));
        if(!rows.length && !status.loading.length && !status.failed.length)lines.push(!status.any?'还没有可用的 Codex 或 Claude Code。在设备页的「设置」里安装。':ui('search').value||view.state||view.devices.size||view.agents.size?'没有符合条件的会话。':'还没有会话。');
        setText('agents-notice',lines.join(''));
        ui('notice').hidden=!lines.length;
        ui('notice').title=status.failed.map(row=>row.name+'：'+row.error).join('\n');
        ui('more').hidden=!status.more || !!view.state;
        markList();
        drawTags();
    }
    function keep(key,stamp,build,fill){
        let entry=items.get(key);
        if(!entry)items.set(key,entry={node:build(),stamp:null});
        if(entry.stamp!==stamp){entry.stamp=stamp;fill(entry.node);}
        return entry.node;
    }
    function markList(){
        const key=page?.thread?draftKey(page):page?.task?page.target.device+'/codex/task/'+page.task:'';
        for(const node of ui('list').children)if(node.dataset.key)setCurrent(node,node.dataset.key===key);
        setCurrent(ui('new'),!!page && !page.thread && !page.task);
    }
    function drawTags(){
        const tags=[...[...view.devices].map(id=>['device/'+id,deviceName(id),()=>view.devices.delete(id),id]),...[...view.agents].map(id=>['agent/'+id,names[id],()=>view.agents.delete(id)]),
            ...(view.archived?[['old','已归档',()=>{view.archived=false;feed.setArchived(false);}]]:[])];
        ui('tags').hidden=!tags.length;
        ui('filter').toggleAttribute('data-on',!!tags.length);
        updateList('agents-tags',tags.map(([key,name])=>[key,name]),()=>tags.map(([,name,drop,device])=>{
            const x=button('',()=>{drop();drawList();drawFilters();});
            x.append(icon('x'));
            x.setAttribute('aria-label','取消筛选 '+name);
            return make('span','tag',device?deviceTag(device):name,x);
        }));
    }
    function drawFilters(){
        if(ui('filters').hidden)return;
        const check=(label,on,change)=>{
            const box=Object.assign(make('input'),{type:'checkbox',checked:on});
            box.addEventListener('change',()=>{change(box.checked);drawList();});
            return make('label','check',box,label);
        };
        const flag=(set,id)=>on=>{if(on)set.add(id);else set.delete(id);};
        const seg=make('div','seg',...[['time','时间'],['project','项目'],['device','设备']].map(([key,label])=>{
            const item=button(label,()=>{view.by=key;try{localStorage.setItem(VIEW,JSON.stringify({by:key}));}catch{ /* 只影响下次打开。 */ }items.clear();ui('list').replaceChildren();drawList();drawFilters();});
            item.setAttribute('aria-pressed',String(view.by===key));
            item.dataset.key=key;
            return item;
        }));
        const ids=[...new Set(feed.sources().map(source=>source.target.device))];
        const reread=btn('重新读取会话列表',()=>{feed.refresh(true);feed.loadGroups(true);});
        ui('filters').replaceChildren(create('h3','分组方式'),seg,create('h3','设备'),...ids.map(id=>check(deviceTag(id),view.devices.has(id),flag(view.devices,id))),
            create('h3','Agent'),...Object.entries(names).map(([id,name])=>check(name,view.agents.has(id),flag(view.agents,id))),
            create('h3','范围'),check('包括 Codex 已归档的会话',view.archived,on=>{view.archived=on;feed.setArchived(on);}),reread);
    }
    function toggleFilters(open=ui('filters').hidden){
        ui('filters').hidden=!open;
        ui('filter').setAttribute('aria-expanded',String(open));
        drawFilters();
        if(!open)ui('filter').focus({preventScroll:true});
    }

    /* 会话内容 */
    // 有些 Agent 会把环境信息当成用户消息写进记录，折叠起来，不当成用户说的话。
    const wrapped=text=>/^\s*<([a-z][\w-]*(?: [\w-]+)?)>[\s\S]*<\/\1>\s*$/i.exec(text)?.[1];
    function messageNodes(p,messages,previous=''){
        return messages.map(message=>{
            const {role,text}=message, tag=role==='user'&&wrapped(text), joined=role!=='user'&&previous===role;
            previous=role;
            if(tag)return make('details','said sub said-context',create('summary','附带的信息：'+tag),create('pre',text,'code'));
            if(role==='user'){const node=make('div','said',text==='[图片]'?make('div','line sub',icon('image'),'图片'):create('div',text,'said-text'));node.dataset.me='';return node;}
            const node=make('div','said',joined?null:create('p',p.label,'sr'),renderAgentMarkdown(text));
            node.toggleAttribute('data-joined',joined);
            return node;
        });
    }
    const nearEnd=()=>{const log=ui('log');return log.scrollHeight-log.scrollTop-log.clientHeight<90;};
    const toEnd=()=>{const log=ui('log');log.scrollTop=log.scrollHeight;markEnd();};
    function markEnd(){const log=ui('log');ui('latest').hidden=log.scrollHeight-log.scrollTop-log.clientHeight<200;}
    function say(p,text){
        const node=messageNodes(p,[{role:'user',text}])[0];
        ui('items').append(node);
        toEnd();
        return node;
    }
    async function read(p,{older=false,force=false,background=false}={}){
        const thread=p.thread;
        if(!thread || submitting || p.reading)return;
        const ticket=++p.readSeq, valid=()=>current(p)&&p.readSeq===ticket, cursor=older?p.before:undefined;
        if(!background){
            p.reading=true;
            controls();
            if(!ui('items').childElementCount)note('正在读取…');
        }
        try{
            if(p.cc && !p.project)throw Error('没有找到这个会话所在的目录，请从列表里重新打开。');
            const result=await client.history(p,thread,cursor,force);
            if(suspended && current(p))await suspended;
            if(!valid())return;
            if(result.thread.thread_id!==thread.thread_id || (p.account && result.owner_account!==p.account) ||
                (thread.workspace && result.thread.workspace!==thread.workspace))throw Error('运行账户或工作目录已经变化，请从列表里重新打开。');
            const turns=JSON.stringify(result.turns);
            if(background && !result.reset && p.latest===turns && result.thread.status===thread.status)return;
            p.latest=older?'':turns;
            p.account=result.owner_account;
            p.thread={...thread,status:result.thread.status,workspace:result.thread.workspace||'',title:result.thread.title||thread.title};
            if(p.thread.title)p.title=p.thread.title;
            const known=p.dir;
            p.dir=p.thread.workspace||p.dir;
            const items=ui('items'), log=ui('log'), height=log.scrollHeight, top=log.scrollTop, end=nearEnd();
            const rows=messageNodes(p,result.turns.flatMap(turn=>turn.messages));
            if(p.cc && (!older || result.reset))p.tail=result.tail;
            p.olderLoaded=older && !result.reset;
            if(p.olderLoaded)items.prepend(...rows);
            else items.replaceChildren(...rows);
            p.before=result.next_cursor;
            if(!rows.length && !older)items.append(create('p','这个会话还没有可以显示的内容。','sub'));
            // 翻看更早的内容时保持阅读位置，后台更新时只有停在底部才跟随。
            log.scrollTop=p.olderLoaded?top+log.scrollHeight-height:background&&!end?top:log.scrollHeight;
            markEnd();
            if(!older)p.running=!p.cc && (result.turns.at(-1)?.status==='inProgress' || result.thread.status==='active');
            p.ready=!!p.thread.workspace && !p.running;
            note(!p.thread.workspace?'这个会话没有记录工作目录，只能查看。':p.running&&!p.task?'这个会话正在别处进行，暂时只能查看。':'');
            layoutPage();
            if(p.dir!==known){scheduleModels(p);inspectGit(p);}
            if(p.running && !p.task)p.modelTimer=setTimeout(()=>{if(current(p)&&!suspended&&!document.hidden)read(p,{background:true,force:true});},8000);
        }catch(error){
            if(!valid())return;
            if(!older && !background)p.ready=false;
            note((background?'没有更新成功，下面是上次的内容。':'')+error.message,true);
        }finally{
            if(valid()){p.reading=false;controls();}
        }
    }

    /* Claude Code：跟随正在进行的一轮。离开页面时停住，回来接着读。 */
    let followTimer;
    function stopFollowing(){clearTimeout(followTimer);if(page)page.followSeq++;}
    function follow(p,sent=false){
        stopFollowing();
        const ticket=p.followSeq, ref={id:p.project.id,session:p.thread.thread_id}, valid=()=>current(p)&&p.followSeq===ticket;
        let changed=sent, retries=0;
        p.idle=false;
        if(sent){p.active=true;controls();}
        async function tick(){
            if(suspended)await suspended;
            if(!valid())return;
            if(document.hidden || p.reading || submitting){followTimer=setTimeout(tick,document.hidden?1500:100);return;}
            try{
                const cursor=p.tail;
                const result=await client.invoke(p,p.enhanced?'live':'state',p.enhanced?{...ref,after:0,...cursor}:ref,true);
                if(suspended)await suspended;
                if(!valid() || result.session_id!==ref.session)return;
                retries=0;
                if(p.tail!==cursor || p.reading){followTimer=setTimeout(tick,100);return;}
                const active=['working','queued','starting','stopping','waiting_input','waiting'].includes(result.phase) || !!result.pending?.length;
                p.active=active;
                p.queued=result.queued||0;
                if(p.enhanced){
                    const tail=result.tail;
                    if(result.mode)p.mode=result.mode;
                    if(result.model)p.currentModel=result.model;
                    if(result.effort)p.currentEffort=result.effort;
                    if(tail?.source && Number.isSafeInteger(tail.after)){
                        append(p,tail);
                        p.tail={source:tail.source,after:tail.after,revision:result.revision};
                    }else if(active && !tail && result.tools?.[0]?.id && result.tools[0].id!==p.live?.tools?.[0]?.id){
                        // 旧版设备只给出临时文字，换了一步时整段重读。
                        await read(p,{force:true});
                        if(!valid())return;
                    }
                    tools.render(p,result,active);
                }
                controls();
                if(active){
                    changed=true;
                    note('');
                    followTimer=setTimeout(tick,result.pending?.length?1000:p.tail?.revision!=null?75:500);
                }else{
                    p.idle=true;
                    if(!changed)return;
                    await read(p,{force:true});
                    if(!valid())return;
                    if(result.phase==='error')note('Claude Code 异常停止。可以重新发送，或在协作台里查看原因。',true);
                    feed.refresh(true,p.target.device);
                }
            }catch(error){
                if(!valid())return;
                note(error.message,true);
                if(++retries<=3)followTimer=setTimeout(tick,500*retries);
                else{p.idle=true;p.active=false;controls();}
            }
        }
        followTimer=setTimeout(tick,0);
    }
    function append(p,tail){
        const items=ui('items'), end=nearEnd();
        if(tail.reset){
            items.replaceChildren();
            p.before=tail.before>0?{before:tail.before,source:tail.source}:null;
        }
        for(const message of tail.messages){
            items.querySelector(':scope>.sub:not(.said)')?.remove();
            const last=items.lastElementChild;
            // 自己刚发的消息已经显示过，收到记录时不再重复。
            if(message.role==='user'){
                const pending=items.querySelector('[data-pending]');
                if(pending && pending.textContent===message.text){delete pending.dataset.pending;continue;}
            }
            items.append(...messageNodes(p,[message],last&&!last.hasAttribute('data-me')?'assistant':''));
        }
        if(end)toEnd();else markEnd();
    }

    /* Codex：按任务编号跟随。结果未知时只查询原任务。 */
    function followTask(p,id,initial){
        stopFollowing();
        const ticket=p.followSeq, valid=()=>current(p)&&p.followSeq===ticket&&p.task===id;
        p.active=true;
        controls();
        async function tick(first=false){
            if(suspended)await suspended;
            if(!valid())return;
            if(document.hidden || submitting){followTimer=setTimeout(()=>tick(first),1000);return;}
            try{
                const task=first && initial?.phase==='complete' && initial.codex_session_id?initial:await client.task(p,id,!first);
                if(suspended)await suspended;
                if(!valid())return;
                p.unsure=false;
                p.dir||=task.cwd||task.workspace||'';
                p.active=openTask(task);
                tools.render(p,{...task.progress,pending:task.pending,cancel_requested:task.cancel_requested},p.active);
                if(task.phase==='complete' && task.codex_session_id)return finish(p,task,!!initial);
                const output=task.result?.content?.map(part=>part.text).filter(Boolean).join('\n\n')||task.error;
                if(output && !p.thread){
                    ui('items').querySelectorAll('[data-output]').forEach(node=>node.remove());
                    const node=messageNodes(p,[{role:'assistant',text:output}])[0];
                    node.dataset.output='';
                    ui('items').append(node);
                }
                p.outcome={error:['失败','error'],cancelled:['已停止','none'],unknown:['待核对','warn']}[task.phase]||null;
                note(task.phase==='unknown'?'不确定这个任务有没有做完，会继续查询原任务。':'');
                if(p.active)followTimer=setTimeout(tick,p.panel&&task.phase==='running'?1100:3000);
                else{
                    p.ready=!!p.thread&&!!p.dir;
                    feed.refresh(true,p.target.device);
                }
                layoutPage();
            }catch(error){
                if(!valid())return;
                p.active=false;
                p.unsure=true;
                note(error.message,true);
                tools.render(p,p.live||{},false);
                controls();
            }
        }
        // 先让提交流程恢复控件，再处理已经完成的任务。
        Promise.resolve().then(()=>tick(true));
    }
    // 任务做完后接到原生会话上。读取记录要走网络，先显示回执里的答复。
    function finish(p,task,submitted){
        p.active=p.running=false;
        p.outcome=null;
        p.thread={thread_id:task.codex_session_id,workspace:p.thread?.workspace||'',title:p.thread?.title||''};
        p.fork=false;
        p.git=null;
        client.clear();
        const answer=task.result?.content?.[1];
        if(submitted && answer?.type==='text' && answer.text && !task.result.isError){
            ui('items').append(...messageNodes(p,[{role:'assistant',text:answer.text}]));
            toEnd();
        }
        trail(AGENTS,address(p),true);
        p.ready=false;
        layoutPage();
        read(p,{force:true});
        inspectGit(p);
        feed.refresh(true,p.target.device);
    }

    /* 发送 */
    // 会话自己的模型不在这台设备的列表里时不记，新建时用不了。
    function saveChoice(p){
        const now=modelNow(p), known=p.models.includes(now)?now:null;
        agentRecents.save({device:p.target.device,path:p.dir,project_id:p.binding?.project.project_id||'',directory_id:p.binding?.project.directory_id,name:p.binding?.name||folderName(p.dir),
            provider:p.provider,model:known?known.preset?'':known.slug:p.model,modelName:known?.name||p.modelName||'',effort:effortNow(p),perm:permNow(p)});
    }
    async function submit(delivery='queue'){
        const p=page;
        if(!p || submitting || ui('send').disabled || (!ui('prompt').value.trim() && !p.files.length))return;
        p.readSeq++;
        p.reading=false;
        if(p.cc)return submitClaude(p,delivery);
        const text=ui('prompt').value.trim()?ui('prompt').value:'请查看所附图片。';
        const args={workspace:p.dir,task:text,...codexPermissions(nativePerm(p.perm||'auto',false)),skip_git_repo_check:bareAccepted.has(bareKey(p))};
        if(p.binding){
            args.weviar_project=p.binding.project;
            args.skip_git_repo_check=true;
            delete args.workspace;
        }
        if(p.thread){
            args.session={thread_id:p.thread.thread_id,action:p.fork?'fork':'resume'};
            // 续接项目会话时，由运行账户找回原来的项目绑定。
            if(!args.skip_git_repo_check)delete args.skip_git_repo_check;
        }
        if(p.model)args.model=p.model;
        if(effortNow(p))args.reasoning_effort=effortNow(p);
        submitting=true;
        controls();
        note('');
        try{
            if(p.files.length)args.inline_images=await tools.encode(p);
            if(!current(p))return;
            const receipt=await agentReceipt([p.owner,p.thread?.thread_id],args);
            if(!current(p))return;
            p.task='codex_'+receipt.id;
            const result=await client.invoke(p,'submit',{...args,request_id:receipt.id});
            if(result.task?.id!==p.task || result.record?.id!==p.task || (p.account && result.task.owner_account!==p.account) ||
                (!p.target.local && result.task.owner_device!==p.target.device))throw Error('收到的任务编号或运行账户对不上。');
            if(!result.record.submission_warning)clearAgentReceipt(receipt);
            saveChoice(p);
            feed.started.set(p.task,text.slice(0,50));
            nodeManagement.clearTasks();
            if(!current(p))return;
            const fresh=!p.thread;
            forget(p);
            p.unsure=false;
            p.title||=text.slice(0,50);
            if(fresh)ui('items').replaceChildren();
            p.ready=false;
            tools.reset(p);
            layoutPage();
            say(p,text);
            if(fresh)trail(AGENTS,address(p),true);
            if(result.record.submission_warning)note(result.record.submission_warning);
            submitting=false;
            followTask(p,p.task,result.record);
        }catch(error){
            if(!current(p))return;
            if(/Git/.test(error.message) && !p.binding){p.git={git:false};p.task=null;note('');}
            else{p.unsure=!!p.task;note(error.message,true);tools.render(p,p.live||{},false);}
        }finally{submitting=false;controls();}
    }
    async function submitClaude(p,delivery){
        const text=ui('prompt').value;
        if(p.unconfirmed && !await WeviarUI.confirm({title:'再次发送',description:'上一条消息不确定有没有送到。仍要再次发送吗？',
            impact:'同样的要求可能被执行两次。可以先在协作台核对会话 '+p.unconfirmed.session+'。',confirmLabel:'再次发送'}))return;
        if(!current(p) || submitting)return;
        submitting=true;
        stopFollowing();
        controls();
        note('');
        try{
            const settings={}, restart=p.resuming || p.fork;
            if(p.enhanced){
                // 页面上显示什么就按什么执行。CLI 重新启动时只带回模型，强度和权限要一并写明。
                if(p.model)settings.model=p.model;
                if((p.effort || p.model || restart) && !p.effortFixed)settings.effort=effortNow(p)||null;
                if(p.perm || (restart && permNow(p)))settings.mode=nativePerm(permNow(p),true);
            }
            const attached=await tools.encode(p);
            if(!current(p))return;
            const ref=await client.sendClaude(p,p.dir,text,()=>current(p),settings,attached,delivery);
            if(!ref || !current(p))return;
            saveChoice(p);
            const fresh=!p.thread || p.fork;
            forget(p);
            p.project={id:ref.id,workspace:p.dir};
            // 执行端已经记下，之后的消息不用再带。模型列表还没读到时先留着，免得名字变回别名。
            const used=p.models.length?modelNow(p):null, level=effortNow(p);
            if(used)Object.assign(p,{currentModel:used.resolved||used.slug,model:'',modelName:''});
            if('effort' in settings)Object.assign(p,{currentEffort:level,effort:''});
            if(settings.mode)Object.assign(p,{mode:settings.mode,perm:''});
            p.resuming=false;
            p.thread={thread_id:ref.session,title:p.fork?'':p.title,workspace:p.dir,managed:true};
            if(fresh){
                p.title=(text||'附件').slice(0,80);
                p.tail=null;
                if(!p.fork)ui('items').replaceChildren();
            }
            p.fork=false;
            p.ready=true;
            layoutPage();
            say(p,text||'附件').dataset.pending='';
            if(fresh)trail(AGENTS,address(p),true);
            submitting=false;
            scheduleModels(p);
            feed.refresh(true,p.target.device);
            follow(p,true);
        }catch(error){
            if(current(p))note(error.message+(p.unconfirmed?' 不会自动重发，请先核对原会话。':''),true);
        }finally{submitting=false;controls();if(current(p) && !p.active && p.thread?.managed && p.enhanced)follow(p);}
    }

    /* 模型目录 */
    function scheduleModels(p){
        clearTimeout(p.modelTimer);
        if(p.provider && (p.enhanced || (!p.cc && p.panel && p.dir)))p.modelTimer=setTimeout(()=>loadModels(p,false),250);
    }
    async function loadModels(p,force,attempt=0){
        const ticket=++p.modelSeq, valid=()=>current(p)&&p.modelSeq===ticket;
        if(suspended)await suspended;
        if(!valid())return;
        p.loadingModels=true;
        tools.choices(p);
        try{
            const data=p.cc?await client.invoke(p,'options',{id:p.project?.id,session:p.thread?.thread_id,refresh:force},force||!!attempt):
                await client.invoke(p,'models',{workspace:p.dir||undefined},force);
            if(!valid())return;
            if(data.refreshing && attempt<10){
                p.modelTimer=setTimeout(()=>{if(valid())loadModels(p,false,attempt+1);},1500);
                if(!data.models?.length)return;
            }
            // Codex 返回的是新会话的默认值，已有的会话沿用自己的模型。
            const own=p.cc || !(p.thread||p.task);
            p.commands=data.commands||[];
            p.models=modelRows(data.models,p.cc);
            p.currentModel=(own&&data.model)||(!p.cc&&p.thread&&feed.find(draftKey(p))?.model)||p.currentModel||'';
            p.currentEffort=(own&&data.effort)||'';
            p.effortFixed=data.effort_fixed===true;
            p.resuming=data.resuming===true && !p.active;
            if(data.mode)p.mode=data.mode;
            // 记住的模型在这台设备上没有时，退回默认，不带着无效的选择发送。
            if(p.model && p.models.length && !p.models.some(row=>row.slugs.includes(p.model))){p.model=p.modelName='';p.effort='';}
            p.modelNote=data.warning||(p.models.length?'':'没有读到模型列表，可以刷新重试。');
        }catch(error){if(valid())p.modelNote=error.message;}
        finally{if(valid()){p.loadingModels=false;controls();tools.choices(p);}}
    }

    const tools=agentTools({ui,client,feed,page:()=>page,current,controls,note,places,choosePlace,loadModels,modelNow,effortNow,shared,nearEnd,toEnd,markEnd,
        refresh(p){if(!current(p))return;if(p.cc)follow(p,true);else if(p.task)followTask(p,p.task);},
        acceptBare(p){bareAccepted.add(bareKey(p));controls();},start,submitting:()=>submitting});

    /* 操作 */
    ui('compose').addEventListener('submit',event=>{event.preventDefault();submit(page?.cc&&page.active?'queue':undefined);});
    ui('steer').addEventListener('click',()=>submit('steer'));
    ui('bare-ok').addEventListener('click',()=>{bareAccepted.add(bareKey(page));controls();ui('prompt').focus();});
    ui('prompt').addEventListener('input',()=>{if(page){drafts.set(draftKey(page),ui('prompt').value);drawSend(page);}});
    ui('prompt').addEventListener('blur',remember);
    ui('prompt').addEventListener('keydown',event=>{
        if(event.isComposing || event.keyCode===229)return;
        if((event.ctrlKey||event.metaKey) && ['ArrowUp','ArrowDown'].includes(event.key)){
            const said=[...ui('items').querySelectorAll('.said[data-me]')].reverse(), p=page;
            if(!said.length)return;
            event.preventDefault();
            if(!p.recall)p.unsent=event.target.value;
            p.recall=Math.max(0,Math.min(said.length,(p.recall||0)+(event.key==='ArrowUp'?1:-1)));
            event.target.value=p.recall?said[p.recall-1].textContent:p.unsent;
            return;
        }
        if((event.key==='/'||event.key==='@') && !event.target.value && !event.ctrlKey && !event.metaKey){
            if(event.key==='/' || tools.can.mention(page)){event.preventDefault();tools.show(event.key==='/'?'commands':'files');}
        }
        if(WeviarUI.sends(event)){event.preventDefault();submit();}
    });
    ui('older').addEventListener('click',()=>read(page,{older:true}));
    ui('log').addEventListener('scroll',markEnd);
    ui('latest').addEventListener('click',toEnd);
    ui('reload').addEventListener('click',()=>{if(page.thread)read(page,{force:true});else if(page.task)followTask(page,page.task);});
    ui('fork').addEventListener('click',()=>{page.fork=true;controls();ui('prompt').focus();});
    ui('browse').addEventListener('click',()=>openDeviceStorage(page.target.device,page.dir,page.target.connection,true));
    ui('shell').addEventListener('click',()=>{
        const {target,dir}=page;
        newTerminalSession({kind:'sessions',endpoint:openTab('sessions',{endpoint:target.device}).slice('sessions:'.length)},dir,target.connection);
    });
    ui('hand').addEventListener('click',()=>WeviarUI.draft('接着做「'+(page.title||'这个会话')+'」。它在 '+deviceName(page.target.device)+' 的 '+page.dir+'，是一个 '+page.label+' 会话。'));
    ui('delegate').addEventListener('click',()=>WeviarUI.draft(ui('prompt').value.trim()));
    ui('console').addEventListener('click',()=>{
        const p=page, peer=findPeer(p.target.device);
        claudeLink(peer,p.target.local,()=>({project:p.project?.id,session:p.thread?.thread_id})).click();
    });
    // 切换会话后旧请求的结果不再改动界面。
    async function act(p,work){
        try{await work();}
        catch(error){if(current(p))note(error.message,true);else WeviarUI.toast(error.message,'danger');}
    }
    ui('rename').addEventListener('click',async()=>{
        const p=page, title=await WeviarUI.ask({title:'重命名会话',label:'名称',value:p.title,confirmLabel:'重命名'});
        if(!title || !current(p) || title===p.title)return;
        act(p,async()=>{
            await client.invoke(p,'rename',{id:p.project.id,session:p.thread.thread_id,title});
            if(current(p)){p.title=p.thread.title=title;layoutPage();}
            feed.refresh(true,p.target.device);
        });
    });
    ui('end').addEventListener('click',async()=>{
        const p=page;
        if(await WeviarUI.confirm({title:'结束进程',description:'结束这个会话的 Claude Code 进程？',impact:'正在做的事会中断，会话记录保留，之后还可以继续。',confirmLabel:'结束进程'}) && current(p))
            act(p,async()=>{await client.invoke(p,'stop',{id:p.project.id,session:p.thread.thread_id});if(current(p))follow(p,true);});
    });
    ui('stop').addEventListener('click',()=>{
        const p=page;
        p.cancelling=true;
        controls();
        act(p,async()=>{
            try{
                if(p.cc)await client.invoke(p,'interrupt',{id:p.project.id,session:p.thread.thread_id});
                else await client.manage(p,'codex-task-cancel',{id:p.task});
                if(current(p))note('已请求停止，正在确认。');
            }finally{p.cancelling=false;if(current(p))controls();}
        });
    });
    ui('search').addEventListener('input',event=>{if(!event.isComposing)feed.search(ui('search').value);});
    ui('search').addEventListener('compositionend',()=>feed.search(ui('search').value));
    ui('states').addEventListener('click',event=>{const control=event.target.closest('button');if(control){view.state=control.dataset.state;drawList();}});
    ui('filter').addEventListener('click',()=>toggleFilters());
    ui('filters').addEventListener('keydown',event=>{if(event.key==='Escape'){event.stopPropagation();toggleFilters(false);}});
    document.addEventListener('pointerdown',event=>{if(!ui('filters').hidden && !event.target.closest('#agents-filters,#agents-filter'))toggleFilters(false);});
    ui('more').addEventListener('click',async()=>{ui('more').disabled=true;await feed.more();ui('more').disabled=false;});
    for(const back of document.querySelectorAll('#agents-view .list-back'))back.addEventListener('click',event=>{event.preventDefault();leave();trail(AGENTS,[]);layoutPage();});

    /* 进出页面 */
    function visit(parts=[]){
        const [device,kind,id]=parts;
        wanted=null;
        if(!device){leave();layoutPage();return;}
        if(device==='new')return start({device:kind,path:id});
        if(page && address(page).join('/')===parts.slice(0,3).join('/') && !page.offline)return;
        const row=feed.find(kind==='task'?[device,'codex','task',id].join('/'):[device,kind,id].join('/'));
        if(row)return open(row,{keepAddress:true});
        if(kind==='task')return open({device,provider:'codex',id:'',workspace:'',task:{id,phase:'running'}},{keepAddress:true});
        // Claude 的会话要先知道它在哪个目录，等列表读到再打开。
        if(kind==='claude' && (device===LOCAL||devices.has(device))){
            leave();
            wanted=parts;
            layoutPage();
            feed.refresh(false,device);
            return;
        }
        if(kind==='codex')open({device,provider:'codex',id,title:'',workspace:''},{keepAddress:true});
        else layoutPage();
    }
    function resolveVisit(){
        if(!wanted || page)return;
        const [device,kind,id]=wanted, row=feed.find([device,kind,id].join('/'));
        if(row){wanted=null;open(row,{keepAddress:true});}
        else if(!feed.source(device,kind)?.loading && feed.source(device,kind)?.at){wanted=null;WeviarUI.toast('没有找到这个会话，它可能已经删除或移走','warn');trail(AGENTS,[],true);layoutPage();}
    }
    function suspend(){
        if(!shown)return;
        shown=false;
        remember();
        tools.close();
        suspended=new Promise(resolve=>{wake=resolve;});
        leftAt=Date.now();
    }
    function show(){
        if(!shown){
            shown=true;
            wake?.();
            suspended=wake=null;
            const away=Date.now()-leftAt, p=page;
            feed.refresh();
            feed.loadGroups();
            // 离开较久后回来，后台更新列表和正文，不清空已经翻到的内容。
            if(p && leftAt && away>=15000 && !submitting && !p.unconfirmed){
                if(p.cc && p.enhanced && p.thread?.managed){if(p.idle)follow(p);}
                else if(p.thread && !p.active && !p.olderLoaded && !p.reading)read(p,{background:true});
            }
        }else feed.sync();
        if(page && page.target.connection!==agentTarget(page.target.device).connection)reopen();
        else if(page?.offline && !deviceState(page.target.device).offline)reopen();
        drawList();
        layoutPage();
    }
    document.addEventListener('wevia-connections-invalidated',event=>{
        // 旧连接上的读取和跟随全部作废。页面随后用新连接重新打开。
        if(page && event.detail.has(page.target.device)){stopFollowing();page.readSeq++;page.reading=false;}
    });
    setInterval(()=>{
        if(!shown || document.hidden)return;
        feed.refreshActive();
        if(Date.now()-listAt>60000){listAt=Date.now();feed.refresh();}
    },15000);

    return {show,suspend,visit,start,open,
        compose:device=>start({device}),
        // 项目页带着目录和绑定来新建，或打开一个已有的项目会话。
        openProject(target,provider,binding,session){
            const device=target.id, path=binding.project.working_directory;
            if(!session)return start({device,path,binding,provider,project_id:binding.project.project_id,directory_id:binding.project.directory_id});
            const id=provider==='claude'?session.id:session.native_session_id;
            open(feed.find([device,provider,id].join('/'))||{device,provider,id,title:session.label,workspace:path,managed:true,binding,project:provider==='claude'?{id:session.native_project_id,workspace:path}:null});
        },
        // 首页用：正在做的、等你确认的，以及最近的几个会话。
        overview(){
            const rows=feed.rows(), lively=rows.filter(row=>['warn','busy'].includes(sessionState(row)?.[1]));
            return [...lively,...rows.filter(row=>!lively.includes(row) && Date.now()-new Date(row.time||0)<86400000).slice(0,3)].map(row=>({key:row.key,device:row.device,label:row.label,title:row.title,time:row.time,state:sessionState(row),
                task:row.task?.id,href:'#/sessions/'+[row.device,...(row.id?[row.provider,row.id]:['task',row.task.id])].map(encodeURIComponent).join('/')}));
        },
        refreshActive:feed.refreshActive};
}

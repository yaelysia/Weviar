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
function applySessionPage(previous,packet) {
    if(!packet?.revision)return null;
    if(!packet.base)return packet.data ? packet : null;
    if(previous?.revision!==packet.base)return null;
    if(packet.revision===packet.base)return {...previous,at:packet.at};
    const {field,data}=packet, rows=previous.data[field];
    if(!['sessions','projects','turns','messages'].includes(field)||!Array.isArray(rows)||!Array.isArray(data?.[field]))return null;
    const restored=data[field].map(row=>Number.isInteger(row)?rows[row]:row);
    if(restored.some(row=>!row||typeof row!=='object'))return null;
    return {revision:packet.revision,at:packet.at,data:{...data,[field]:restored}};
}

// A steer adds another user item to the same native turn. Older CLIs do
// not always retain clientId, so distinguish repeated text by its position.
function codexGuideRecorded(guide,turns){
    const users=turns.find(t=>t.id===guide.turn)?.messages.filter(m=>m.role==='user')||[];
    return users.some(m=>m.input_id===guide.request) || users.length>=guide.count;
}

function codexStreamText(progress,recent,guide){
    const text=progress.partial||'', id=progress.partial_id;
    if(!text)return '';
    if(guide && (id && guide.itemId?id===guide.itemId:guide.text===text))return '';
    if(id && recent?.some(row=>row.message.item_id===id))return '';
    const last=recent?.at(-1)?.message;
    if(last?.role==='assistant' && last.text===text && !(id && last.item_id))return '';
    return text;
}

function agentSessionClient(request) {
    const cache=agentReadCache();
    const pages=new Map();
    const supports=()=>typeof snapshot!=='undefined' && snapshot?.local?.capabilities?.includes('agent.session.sync.v1');
    const supported=(op,args)=>supports() && ['sessions','projects','messages','history'].includes(op) &&
        !args.query && args.cursor==null && args.before==null;
    const keyOf=(p,op,params)=>JSON.stringify([p.owner,p.provider,p.cc?null:p.target.sessionScope,op,params.thread_id,params.id,params.session,params.limit,!!params.archived]);
    let epoch=0;
    function forget(){epoch++;pages.clear();cache.clear();}
    document.addEventListener('wevia-connections-invalidated',event=>{
        epoch++;
        for(const [key,row] of pages)if(event.detail.has(row.device))pages.delete(key);
    });
    async function sync(p,op,args,{cached=false,force=false,signal}={}){
        const key=keyOf(p,op,args), previous=pages.get(key), ticket=epoch;
        if(cached && previous && Date.now()>=previous.at && Date.now()-previous.at<86400000)return previous;
        const body={action:'session-read',id:'agent.'+p.provider+'.'+op,arguments:args,cached,refresh:force};
        const packet=await request({...body,base:previous?.revision},{signal});
        let page=applySessionPage(previous,packet);
        if(!cached && !page)page=applySessionPage(null,await request(body,{signal}));
        if(!page)return null;
        const {owner_account,device}=page.data;
        if((p.account && p.account!==owner_account)||(!p.target.local && device!==p.target.device))
            throw Error('设备或运行账户已变化，请重新打开这个会话。');
        page.device=p.target.device;
        if(cached && ticket!==epoch)return null;
        const newer=pages.get(key);
        if(ticket===epoch && (newer===previous || !cached && (!newer || newer.at<=page.at))){
            pages.delete(key);
            if(JSON.stringify(page.data).length<=512000)pages.set(key,page);
            if(pages.size>40)pages.delete(pages.keys().next().value);
        }
        return page;
    }
    async function saved(p,op,params={}){
        if(!supported(op,params))return null;
        const {device,connection}=p.target;
        try{
            return await sync(p,op,{device,connection,owner_account:p.account,...params},
                {cached:true,signal:AbortSignal.timeout(2200)});
        }catch{return null;}
    }
    function invoke(p,op,params={},force=false) {
        const {device,connection,local}=p.target;
        const provider=p.provider;
        const args={device,connection,owner_account:p.account,...params};
        const load=async()=>{
            const history=['state','messages','history'].includes(op);
            const controller=op==='live'?p.liveRead:history?p.historyRead:op==='sessions'&&params.query?p.searchRead:null;
            const deadline=AbortSignal.timeout(op==='live'?25000:history?30000:op==='sessions'||op==='projects'?35000:45000);
            const signal=controller?AbortSignal.any([controller.signal,deadline]):
                ['projects','sessions','messages','history','state','options','models','limits','tool'].includes(op)?deadline:undefined;
            const result=supported(op,args)?(await sync(p,op,args,{force,signal}))?.data:
                await request({action:'agent-'+provider,id:'agent.'+provider+'.'+op,arguments:args},{signal});
            if(!result)throw Error('未收到会话内容，请重试。');
            const owner=result.task || result;
            if ((owner.owner_account && p.account && p.account!==owner.owner_account) ||
                (!local && result.device && result.device!==device))
                throw Error('设备或运行账户已变化，请重新打开这个会话。');
            return result;
        };
        if (['limits','live','tool','messages','history','state'].includes(op)||params.query||supported(op,args)) return load();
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
        // 连续调用工具时，最新一页可能没有可显示的正文。只往前找少量页，
        // 增量读取仍从原来的末尾开始，翻得更远由用户决定。
        for(let i=0;!cursor && !result.messages.length && result.before>0 && i<3;i++){
            const older=await invoke(p,'messages',{...ref,before:result.before,source:result.source},force);
            if(older.reset || older.source!==result.source){result=older;break;}
            result={...result,before:older.before,messages:older.messages};
        }
        // 织域启动的会话可能已经收到消息，但还没有记录文件。
        if (!cursor && thread.managed && !result.source && !result.messages.length)
            result=await invoke(p,'state',ref,force);
        if (result.session_id && result.session_id!==ref.session) throw Error('Claude Code 会话已变化。');
        const next_cursor=result.before>0 ? {before:result.before,source:result.source} : null;
        return {thread,owner_account:result.owner_account,next_cursor,reset:result.reset,
            tail:result.source && Number.isSafeInteger(result.after)?{source:result.source,after:result.after}:null,
            turns:[{messages:result.messages}]};
    }
    async function sendClaude(p,workspace,text,current,settings,files,delivery,progress) {
        let id=p.project?.id;
        let opened;
        if (!p.thread && p.binding) {
            progress('正在打开项目会话');
            const project=p.binding.project;
            const receipt=await agentReceipt([p.owner,'claude',project],text);
            if (!current()) return;
            const result=await manage(p,'project-claude-open',{project,session:'',request_id:receipt.id});
            if (!result.id || !result.session) throw Error('没有收到会话编号，请更新那台设备的织域。');
            id=result.id;
            opened={session_id:result.session};
            clearAgentReceipt(receipt);
        } else if (!id || (!p.thread && p.project.workspace!==workspace)) {
            progress('正在登记目录');
            const project=await invoke(p,'register_project',{workspace});
            if (!project.id) throw Error('没有收到目录编号。');
            id=project.id;
        }
        if (!current()) return;
        let thread=p.thread;
        if (thread && p.fork) {
            progress('正在分出会话');
            // 分出的会话先建好，再把消息发给它，原会话不受影响。
            const copy=await invoke(p,'fork',{id,session:thread.thread_id});
            if (!copy.session_id || copy.session_id===thread.thread_id) throw Error('没有分出新会话，消息没有发送。');
            if (!current()) return;
            opened={session_id:copy.session_id};
            thread=null;
        }
        if (!opened && !thread?.managed) progress(thread?'正在接回会话':'正在创建会话');
        opened ??= thread?.managed ? {session_id:thread.thread_id} : thread
            ? await invoke(p,'resume',{id,session:thread.thread_id}) : await invoke(p,'create',{id});
        if (!opened.session_id || (thread && opened.session_id!==thread.thread_id))
            throw Error('Claude Code 返回的会话与选择不一致。');
        if (!current()) return;
        const ref={id,session:opened.session_id};
        if (Object.keys(settings).length) {
            progress('正在应用会话设置');
            const applied=await invoke(p,'configure',{...ref,...settings});
            if (!applied.ok) throw Error('那台设备没有确认模型或权限设置，消息没有发送。');
            if (!current()) return;
        }
        progress(files.length?'正在发送附件':delivery==='steer'?'正在发送引导':'正在发送');
        p.unconfirmed=ref;
        const result=await invoke(p,files.length?'attach':'send',{...ref,text,message_mode:delivery,
            ...(files.length?{files}:{})});
        if (result.session_id!==ref.session || !result.id) throw Error('没有收到发送结果。');
        p.unconfirmed=null;
        return {...ref,inputId:result.id};
    }
    const summaries=new Map();
    function manage(p,operation,params,options) {
        const call=()=>request({action:'node-manage',endpoint:p.target.device,connection:p.target.connection,operation,params},options);
        if(operation!=='agent-workspace' || params.view!=='summary')return call();
        // 标题和工作区同时需要 Git 状态，只合并正在进行的同目录查询。
        const key=JSON.stringify([p.owner,p.target.connection,params.workspace]);
        if(!summaries.has(key))summaries.set(key,call().finally(()=>summaries.delete(key)));
        return summaries.get(key);
    }
    async function task(p,id,force) {
        const data=p.panel ? await manage(p,'codex-task-progress',{id},{signal:AbortSignal.timeout(30000)}) :
            await nodeManagement.readTasks({id:p.target.device,connection:p.target.connection},id,force);
        if (data.id!==id) throw Error('任务编号不匹配');
        return data;
    }
    return {invoke,history,sendClaude,manage,task,clear:cache.clear,saved,supports,forget};
}

function agentProviders(target){
    if(!target.local && !target.connection)return [];
    const result=[];
    if(target.caps.includes('agent.codex.history.v1'))result.push(['codex','Codex']);
    if(target.caps.includes('agent.claude-code.console'))result.push(['claude','Claude Code']);
    return result;
}

// 会话页和中控共用，流式文字也走这里。不解释 HTML，不加载远端图片。
function agentMarkdown(){
    if(agentMarkdown.parser)return agentMarkdown.parser;
    const markdown=window.markdownit({html:false,breaks:true,linkify:true});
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
    agentMarkdown.parser=markdown;
    return markdown;
}
function prepareAgentBlocks(body){
    for(const a of body.querySelectorAll('a')) { a.target='_blank'; a.rel='noopener noreferrer'; }
    for(const code of body.querySelectorAll('pre>code')){
        const copy=button('复制',async()=>{
            try{await navigator.clipboard.writeText(code.textContent);copy.textContent='已复制';}
            catch{copy.textContent='复制失败';}
        },'agent-copy');
        code.before(copy);
    }
}
function renderAgentMarkdown(text){
    const body=create('div','','agent-answer');
    body.innerHTML=agentMarkdown().render(text || '');
    prepareAgentBlocks(body);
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
const agentOwner=target=>[target.device,target.account,...target.identity];
const sessionHref=row=>'#/sessions/'+[row.device,...(row.id?[row.provider,row.id]:['task',row.task.id])].map(encodeURIComponent).join('/');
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
            const target=agentTarget(id), owner=agentOwner(target);
            for(const provider of ['codex','claude'])known.add(JSON.stringify([owner,provider]));
            const providers=agentProviders(target);
            // 只能接任务、读不到历史的旧版设备，仍然列出它的任务。
            if(!providers.some(([name])=>name==='codex') && target.caps.includes('agent.codex.owned.v1') && (target.local||target.connection))
                providers.push(['codex','Codex',true]);
            for(const [provider,label,tasksOnly] of providers){
                const identity=JSON.stringify([owner,provider]), existing=sources.get(identity);
                const old=provider==='codex' && existing?.target.sessionScope!==target.sessionScope?null:existing;
                reachable.add(identity);
                if(old && old.target.connection===target.connection && old.tasksOnly===!!tasksOnly){old.target=target;old.offline=false;continue;}
                // 重连时只保留可回看的记录。搜索、游标和未完成的读取都属于旧连接。
                const pages=new Map();
                if(old)for(const [key,page] of old.pages)if(!page.query)pages.set(key,{rows:page.rows});
                sources.set(identity,{identity,owner,target,provider,label,tasksOnly:!!tasksOnly,cc:provider==='claude',account:target.account||undefined,
                    pages,tasks:old?.tasks||[],error:'',at:0,version:0,loading:false,offline:false});
            }
        }
        for(const [identity,source] of sources){
            if(!known.has(identity))sources.delete(identity);
            else if(!reachable.has(identity)){source.offline=true;source.loading=false;source.taskRead=null;source.version++;}
        }
    }
    const codexRow=thread=>({id:thread.thread_id,title:thread.title,workspace:thread.workspace,time:millis(thread.updated_at),phase:thread.status,model:thread.model});
    const claudeRow=(session,project)=>({id:session.session_id,title:session.title||session.summary||session.first_prompt,workspace:session.cwd||project.workspace,time:millis(session.last_modified),
        phase:session.phase,managed:!!session.route_id,project:{id:project.id,workspace:project.workspace},text:[session.summary,session.first_prompt]});
    async function restoreList(source,current){
        if(!client.saved || source.tasksOnly || source.pages.size)return;
        const saved=await client.saved(source,source.cc?'projects':'sessions',source.cc?{}:{query:'',archived:false});
        if(!current() || !saved || source.pages.size)return;
        if(!source.cc){
            source.pages.set('threads',{rows:saved.data.sessions.map(codexRow),cached:true});
            source.previewAt=saved.at;
            notify();
            return;
        }
        // Leave browser connections available for the open conversation and its progress.
        const queue=saved.data.projects.values();
        async function restoreDirectories(){
            for(const project of queue){
                if(!current() || !source.loading)return;
                if(source.pages.has(project.id))continue;
                const page=await client.saved(source,'sessions',{id:project.id});
                if(!current() || !source.loading)return;
                if(!page || source.pages.has(project.id) ||
                    (source.projects&&!source.projects.some(p=>p.id===project.id)))continue;
                source.pages.set(project.id,{cached:true,rows:page.data.sessions.map(r=>claudeRow(r,project))});
                source.previewAt=Math.min(source.previewAt||page.at,page.at);
                notify();
            }
        }
        void restoreDirectories();
        void restoreDirectories();
    }
    async function readClaude(source,force,current){
        const result=await client.invoke(source,'projects',{},force);
        if(!current())return;
        source.account=result.owner_account;
        const projects=[...result.projects].sort((a,b)=>Number(b.id===result.selected)-Number(a.id===result.selected));
        const ids=new Set(projects.map(p=>p.id));
        for(const key of source.pages.keys())if(!ids.has(key))source.pages.delete(key);
        source.projects=projects;
        const errors=new Set(result.warning?[result.warning]:[]);
        source.refreshing=!!result.refreshing;
        const failed=message=>{errors.add(message);source.error=[...errors].join('。');};
        // 每台设备同时只读两个目录，读完一个就显示一个。
        const queue=projects.values();
        await Promise.all([1,2].map(async()=>{
            for(const project of queue){
                if(!current())return;
                try{
                    const page=await client.invoke(source,'sessions',{id:project.id,refresh:force},force);
                    if(!current())return;
                    source.pages.set(project.id,{rows:page.sessions.map(row=>claudeRow(row,project))});
                    if(page.warning)failed(page.warning);
                    if(page.refreshing)source.refreshing=true;
                    notify();
                }catch(error){
                    if(!current())return;
                    failed(error.message);
                    notify();
                }
            }
        }));
        if(errors.size)throw Error([...errors].join('。'));
    }
    const scopes=()=>archived?[false,true]:[false];
    const pageKey=(text,archive)=>(text?'search:':'')+(archive?'archived':'threads');
    async function readThreads(source,text,archive,{force=false,append=false,current=()=>true}={}){
        const key=pageKey(text,archive);
        let page=source.pages.get(key);
        if(append && (!page?.cursor || page.read))return;
        if(page?.read?.append)return; // 定时刷新不能打断翻页。
        if(!page)source.pages.set(key,page={query:text,rows:[]});
        const ticket=page.read={append};
        const valid=()=>current() && sources.get(source.identity)===source && !source.offline &&
            source.pages.get(key)===page && page.read===ticket;
        try{
            const result=await client.invoke(source,'sessions',{query:text,archived:archive,cursor:append?page.cursor:undefined},force);
            if(!valid())return;
            source.account=result.owner_account||source.account;
            page.cached=false;
            if(!append && !archive && !text && (!source.fullAt || force))source.fullAt=Date.now();
            const rows=result.sessions.map(row=>({...codexRow(row),archived:archive}));
            // 只有首页还带游标时，才保留已展开的后续页。
            const keepTail=page.expanded && !!result.next_cursor;
            const all=append?[...page.rows,...rows]:keepTail?[...rows,...page.rows]:rows;
            const seen=new Set();
            page.rows=all.filter(row=>!seen.has(row.id) && seen.add(row.id));
            if(append || !keepTail)page.cursor=result.next_cursor;
            page.expanded=append || keepTail;
        }catch(error){
            if(valid())throw error;
        }finally{
            if(page.read===ticket)page.read=null;
            notify();
        }
    }
    const readScopes=(source,text,options)=>scopes().map(archive=>readThreads(source,text,archive,options));
    async function queryPages(append=false){
        const pending=[];
        for(const source of sources.values()){
            if(source.cc || source.tasksOnly || source.offline)continue;
            for(const read of readScopes(source,query,{append})){
                pending.push(read.catch(error=>{source.error=error.message;}));
            }
        }
        await Promise.all(pending);
        notify();
    }
    async function readTasks(source,force){
        if(!source.target.caps.includes('agent.codex.owned.v1'))return;
        // 首页和会话页可能先后读取任务，较晚发起的读取优先。
        const ticket=source.taskRead={};
        const result=await nodeManagement.readTasks({id:source.target.device,connection:source.target.connection},null,force);
        if(source.taskRead!==ticket || sources.get(source.identity)!==source)return;
        source.tasks=result.jobs||[];
        notify();
    }
    async function read(source,force){
        const version=++source.version, current=()=>sources.get(source.identity)===source && source.version===version;
        clearTimeout(source.catalogTimer);
        source.error='';
        source.refreshing=false;
        source.loading=true;
        notify();
        if(client.supports?.() && !source.pages.size) {
            await restoreList(source,current);
            if(!current())return;
        }
        const jobs=source.cc?[readClaude(source,force,current)]:[readTasks(source,force)];
        if(!source.cc && !source.tasksOnly){
            const repair=force || !!source.fullAt && Date.now()-source.fullAt>300000;
            for(const text of query?['',query]:[''])jobs.push(...readScopes(source,text,{force:repair,current}));
        }
        const results=await Promise.allSettled(jobs);
        if(!current())return;
        source.loading=false;
        source.at=Date.now();
        source.error=results.find(result=>result.status==='rejected')?.reason.message||'';
        if(!source.error)source.previewAt=0;
        if(source.refreshing && !source.error){
            source.catalogTimer=setTimeout(()=>{if(current() && !source.offline && !document.hidden)read(source,false);},3000);
        }
        notify();
    }
    function refresh(force=false,device,provider,priority,newOnly=false){
        sync();
        const ordered=[...sources.values()];
        if(priority?.size)ordered.sort((a,b)=>Number(priority.has(b.target.device))-Number(priority.has(a.target.device)));
        for(const source of ordered){
            if(source.offline || (newOnly && source.at) || (device && source.target.device!==device) || (provider && source.provider!==provider))continue;
            if(force || (!source.loading && Date.now()-source.at>(source.error?30000:15000)))read(source,force);
        }
        notify();
    }
    // The write receipt already identifies this session. Do not make the
    // first live update compete with a scan of every project and provider.
    function updateClaude(p,phase,updated=false){
        const source=sources.get(JSON.stringify([p.owner,p.provider]));
        if(!source || source.target.connection!==p.target.connection)return;
        const rows=source.pages.get(p.project.id)?.rows||[], id=p.thread.thread_id;
        const item=rows.find(item=>item.id===id);
        if(phase){
            if(item && (item.phase!==phase || updated)){
                item.phase=phase;
                if(updated)item.time=Date.now();
                notify();
            }
            return;
        }
        const row={...item,id,title:p.title,workspace:p.dir,
            project:p.project,time:Date.now(),managed:true,phase:'queued'};
        source.pages.set(p.project.id,{rows:[row,...rows.filter(item=>item.id!==id)]});
        notify();
    }
    // 首页只关心正在做的和等人处理的：Codex 看任务，Claude Code 看会话状态。
    function refreshActive(){
        sync();
        for(const source of sources.values()){
            if(source.offline || source.loading)continue;
            if(source.cc){ if(Date.now()-source.at>20000)read(source,false); }
            else readTasks(source,false).catch(()=>{ /* 打开会话页时会写明读不到。 */ });
        }
    }
    function search(text){
        const next=text.trim();
        clearTimeout(searchTimer);
        if(query!==next)for(const source of sources.values()){
            if(source.cc)continue;
            source.searchRead?.abort();
            if(typeof AbortController!=='undefined')source.searchRead=new AbortController();
            source.pages.delete('search:threads');
            source.pages.delete('search:archived');
        }
        query=next;
        notify();
        if(query)searchTimer=setTimeout(()=>queryPages(),350);
    }
    function eachBase(source,visit){
        for(const page of source.pages.values())if(!page.query)page.rows.forEach(visit);
    }
    const rank=item=>(item.managed?2:0)+(item.project?.workspace===item.workspace?1:0);
    function matchingRows(wanted){
        const out=new Map(), text=wanted?'':query.toLowerCase();
        for(const source of sources.values()){
            const {device}=source.target, prefix=device+'/'+source.provider+'/';
            if(wanted && !wanted.startsWith(prefix))continue;
            const add=row=>{
                const key=prefix+(row.id||'task/'+row.task.id);
                const old=out.get(key);
                // Prefer the live route, then the owning worktree, regardless of response order.
                if(!old || (source.provider==='claude' && rank(row)>rank(old)))out.set(key,{...row,key,device,provider:source.provider,label:source.label,offline:source.offline});
            };
            const includes=value=>typeof value==='string' && value.toLowerCase().includes(text);
            const whole=!text || includes(deviceName(device)) || includes(source.label);
            const match=row=>whole || includes(row.title) || includes(row.workspace) || includes(row.id) || row.text?.some(includes);
            if(text && !source.cc)for(const archive of scopes()){
                const page=source.pages.get(pageKey(query,archive));
                if(page?.query===query)page.rows.forEach(add);
            }
            // A task must not bring back a thread excluded by the current search.
            const hidden=!whole && source.tasks.length?new Set():null;
            eachBase(source,whole?add:row=>{
                if(match(row))add(row);
                else hidden?.add(row.id);
            });
            const page=source.pages.get('threads');
            const oldest=page?.cursor && source.tasks.length?page.rows.reduce((t,row)=>Math.min(t,row.time),Infinity):null;
            for(const job of source.tasks){
                const row=out.get(prefix+(job.codex_session_id||'task/'+job.id)), time=millis(job.updated_at||job.created_at);
                if(row){ if(!row.task || openTask(job))row.task=job; continue; }
                // 更早的已结束任务等翻到那一页再显示，免得没有标题。
                if(hidden?.has(job.codex_session_id) || (oldest!=null && time<oldest && !openTask(job)))continue;
                const path=job.cwd||job.workspace, item={id:job.codex_session_id||'',title:job.title||started.get(job.id)||folderName(path)+' 里的任务',workspace:path,time,task:job};
                if(match(item))add(item);
            }
        }
        return out;
    }
    function rows(){
        return [...matchingRows().values()].sort((a,b)=>b.time-a.time||a.key.localeCompare(b.key));
    }
    let loadingGroups;
    async function loadGroups(force=false){
        if(loadingGroups)return loadingGroups;
        if(!force && Date.now()-groupsAt<30000)return groups;
        loadingGroups=projectView.agentDirectories(agentTarget(LOCAL),()=>true,null,force)
            .then(value=>{groups=value;groupsAt=Date.now();notify();return groups;})
            .catch(()=>{groups=[];return groups;})
            .finally(()=>{loadingGroups=null;});
        return loadingGroups;
    }
    function status(){
        const count=new Map(), loading=[], failed=[];
        let more=false, ready=false;
        for(const {target:{device}} of sources.values())count.set(device,(count.get(device)||0)+1);
        for(const source of sources.values()){
            const id=source.target.device, device=deviceName(id), label=count.get(id)>1?source.label:'';
            const name=device+(label?' 的 '+label:'');
            if(source.loading || source.refreshing || [...source.pages.values()].some(page=>page.read))loading.push(name);
            if(source.error)failed.push({name,device,label,error:source.error,target:id,provider:source.provider});
            if(!source.offline && !source.cc && scopes().some(archive=>source.pages.get(pageKey(query,archive))?.cursor))more=true;
            if(source.at)ready=true;
        }
        const at=[...sources.values()].map(s=>s.previewAt).filter(Boolean);
        return {loading,failed,more,any:!!sources.size,ready,previewAt:at.length?Math.min(...at):0};
    }
    return {sync,refresh,refreshActive,updateClaude,search,more:()=>queryPages(true),rows,status,loadGroups,started,
        get archived(){return archived;},
        setArchived(value){
            archived=value;
            clearTimeout(searchTimer);
            for(const source of sources.values()){
                if(source.cc)continue;
                // A previously expanded active page may now include archived rows.
                source.pages.clear();
            }
            refresh(true);
        },
        groups:()=>groups,source:(device,provider)=>[...sources.values()].find(source=>source.target.device===device&&source.provider===provider),
        sources:()=>[...sources.values()],eachBase,find:key=>matchingRows(key).get(key)};
}

// 每个目录记住上次用的 Agent、模型、强度和权限，新建页据此给出最近的组合。
const agentRecents=(()=>{
    const KEY='weviar.sessions.recent';
    function all(){
        const list=WeviarUI.prefs.load(KEY);
        return Array.isArray(list)?list.filter(row=>row?.device&&row.path&&row.provider):[];
    }
    const same=(a,b)=>a.device===b.device && a.path===b.path && (a.project_id||'')===(b.project_id||'');
    function save(row){
        const list=[{...row,at:Date.now()},...all().filter(old=>!(same(old,row) && old.provider===row.provider))].slice(0,16);
        WeviarUI.prefs.save(KEY,list);
    }
    return {all,save,find:place=>all().find(row=>same(row,place))};
})();

function createAgentPage(request){
    const ui=name=>document.getElementById('agents-'+name);
    const {make,icon,state:badge}=WeviarUI;
    const client=agentSessionClient(request), feed=createSessionFeed(client,()=>{drawList();resolveVisit();settlePlace();drawNew();homePage()?.refresh();});
    const names={codex:'Codex',claude:'Claude Code'};
    let page=null, shown=false, suspended=null, wake=null, leftAt=0, wanted=null, listAt=0;
    const note=(text,error=false)=>{
        setText('agents-status',text||'');
        ui('status').hidden=!text;
        ui('status').classList.toggle('near',error);
    };

    /* 草稿按会话保存在本机，关掉页面再打开还在。附件只在这次打开期间保留。 */
    const DRAFTS='weviar.sessions.drafts', prefix=DRAFTS+'/', drafts=new Map();
    const draftKey=p=>p.thread?[p.target.device,p.provider,p.thread.thread_id].join('/'):
        p.task?[p.target.device,'codex','task',p.task].join('/'):
        JSON.stringify(['new',p.owner||[p.target.device,p.target.account],p.provider,p.dir,p.binding?.project.project_id||p.projectId,p.binding?.project.directory_id||p.directoryId]);
    function draftFor(key){
        let draft=drafts.get(key);
        if(!draft)drafts.set(key,draft={text:''});
        return draft;
    }
    const legacyDrafts=()=>new Map(JSON.parse(localStorage.getItem(DRAFTS))||[]);
    const ownsDraft=(attempt,text,files)=>attempt.draft===text && attempt.attachments.length===files.length &&
        attempt.attachments.every((file,i)=>file===files[i]);
    function readDraft(key){
        const d=draftFor(key);
        if(d.unsaved)return d.text;
        try{
            const raw=localStorage.getItem(prefix+key);
            // 清除失败时仍要读回原文。空值也可能遮住旧版草稿，不能复用。
            if(d.text && raw!=null && d.raw===raw)return d.text;
            const value=raw==null?legacyDrafts().get(key):JSON.parse(raw).text;
            // Another tab can replace a draft with the same text. Its receipt is independent.
            if(d.raw!==undefined && d.raw!==raw)delete d.attempt;
            d.raw=raw;
            d.text=typeof value==='string'?value:'';
        }catch{ /* 隐私模式下保留当前窗口的内容。 */ }
        return d.text;
    }
    function storeDraft(key,d,text){
        if(d.text===text)return;
        d.text=text;
        const id=prefix+key;
        try{
            const previous=localStorage.getItem(id);
            if(d.raw!==undefined && d.raw!==previous){
                if(!d.unsaved)WeviarUI.toast('其他窗口已修改这份草稿，本次修改仅保留在当前窗口。','warn');
                d.unsaved=true;
                return;
            }
            const legacy=!d.text && !key.startsWith('[') && legacyDrafts().has(key);
            const raw=d.text||legacy?JSON.stringify({text:d.text,at:Date.now()}):null;
            if(raw===null)localStorage.removeItem(id);else localStorage.setItem(id,raw);
            d.raw=raw;
            d.unsaved=false;
            if(previous==null && d.text){
                const keys=Object.keys(localStorage).filter(k=>k.startsWith(prefix));
                if(keys.length>40){
                    const old=keys.filter(k=>k!==id).map(k=>[k,JSON.parse(localStorage.getItem(k))])
                        .filter(([,entry])=>entry?.text).sort((a,b)=>a[1].at-b[1].at);
                    for(const [k] of old.slice(0,Math.max(0,old.length-39)))localStorage.removeItem(k);
                }
            }
        }catch{
            if(!d.unsaved)WeviarUI.toast('草稿无法保存到浏览器，完整内容仅保留在当前窗口。','warn');
            d.unsaved=true;
        }
    }
    function clearDraft(key){
        const d=draftFor(key);
        storeDraft(key,d,'');
        // The next edit must still detect changes made by another window.
        drafts.set(key,{text:'',raw:d.raw});
    }
    function remember(){
        if(!page)return;
        const {sending,files}=page, typed=ui('prompt').value;
        const key=sending?.key||draftKey(page), d=draftFor(key);
        const text=typed||sending?.draft||'';
        if(sending && !typed)d.attempt=sending;
        else if(d.attempt && (sending || !ownsDraft(d.attempt,text,files)))delete d.attempt;
        storeDraft(key,d,text.trim()?text:'');
        d.files=files.length && !(sending && typed)?files:undefined;
    }
    function restoreDraft(p,initial){
        const key=draftKey(p), text=readDraft(key);
        p.restoredDraft=initial!=null || !!text;
        ui('prompt').value=initial??text;
        p.files=initial==null?drafts.get(key)?.files||[]:[];
        if(initial==null)restoreRecovery(p);
    }
    // 切走时保留另一份草稿和待核对标记。附件和备用草稿只在当前页面内存里。
    const recoveries=new Map();
    const recoveryKey=p=>JSON.stringify([p.owner,p.provider,p.dir,p.sending?.key||draftKey(p)]);
    function stashRecovery(p){
        const {sending,unconfirmed}=p;
        const otherDraft=sending && ui('prompt').value?
            {text:sending.draft,files:p.files,original:true,attempt:sending}:p.otherDraft;
        if(!otherDraft && !unconfirmed)return;
        const sendError=p.sendError || (unconfirmed?'发送结果待核对，请先查看原会话。':'');
        recoveries.set(recoveryKey(p),{otherDraft,unconfirmed,sendError,uncertainAttempt:unconfirmed && (sending||p.uncertainAttempt)});
        if(recoveries.size>40)recoveries.delete(recoveries.keys().next().value);
    }
    function restoreRecovery(p){
        const key=recoveryKey(p), saved=recoveries.get(key);
        if(!saved)return;
        recoveries.delete(key);
        Object.assign(p,saved);
        if(p.sendError)note(p.sendError,true);
    }

    // 只保留当前账户、连接和目录下最近翻阅的少量正文。运行状态、审批和工具从执行端重新核对。
    const reading=new Map();
    const viewKey=p=>JSON.stringify([p.owner,p.project?.id,draftKey(p),p.cc?null:p.target.sessionScope]);
    const syncTime=at=>new Date(at).toLocaleTimeString('zh-CN',{hour:'2-digit',minute:'2-digit'});
    function historyHint(p){
        if(!current(p))return;
        const prior=p.previewAt?'已显示 '+syncTime(p.previewAt)+' 的记录。':'';
        const message=p.historyError || (p.offline?'设备离线，恢复后自动同步。':p.previewAt?'正在同步最新内容…':p.historyWarning||'');
        setText('agents-history-text',prior+message);
        ui('history-note').hidden=!(prior||message);
        ui('history-note').classList.toggle('near',!!p.historyError);
        ui('retry-history').hidden=!p.historyError||p.offline;
        ui('retry-history').disabled=p.reading||!!p.sending;
    }
    async function preview(p){
        if(!client.supports()||!p.thread||p.cc&&!p.project)return;
        const saved=await client.saved(p,p.cc?'messages':'history',p.cc?
            {id:p.project.id,session:p.thread.thread_id}:{thread_id:p.thread.thread_id,limit:5});
        if(!current(p)||p.invalidated||p.loaded||p.sending||!saved||p.receipt||p.echoes.length)return;
        const result=saved.data;
        if(p.cc && result.session_id && result.session_id!==p.thread.thread_id)return;
        if(!p.cc && (result.thread?.thread_id!==p.thread.thread_id || p.dir && result.thread.workspace!==p.dir))return;
        const turns=p.cc?[{messages:result.messages}]:result.turns;
        if(!turns?.some(t=>t.messages?.length))return;
        historyRows(p,{turns},false);
        p.previewAt=saved.at;
        p.before=null;
        ui('log').scrollTop=ui('log').scrollHeight;
        note('');
        historyHint(p);
    }
    function rememberPosition(p){
        if(!p.thread || p.invalidated || p.offline || p.sending || p.unsure || p.unconfirmed)return;
        const input=ui('prompt'), log=ui('log'), items=ui('items');
        const mark={selection:[input.selectionStart,input.selectionEnd,input.selectionDirection],top:log.scrollTop};
        if(p.loaded && !p.echoes.length && !p.submission && !p.waitingGuide &&
            items.childElementCount<=400 && items.textContent.length<=512000){
            mark.nodes=[...items.childNodes];
            const {latest,recent,before,tail,paged,running,lastAssistant}=p;
            mark.history={latest,recent,before,tail,paged,running,lastAssistant,checkedAt:p.checkedAt};
            mark.bottom=nearEnd();
        }
        reading.set(viewKey(p),mark);
        if(reading.size>8)reading.delete(reading.keys().next().value);
    }

    /* 当前会话。一次选择对应一个对象，切换后旧对象的迟到结果都会被丢弃。 */
    function conversation(target,provider){
        const caps=target.caps, cc=provider==='claude';
        return {target,provider,cc,label:names[provider]||'',owner:agentOwner(target),account:target.account||undefined,
            canSend:cc || !!provider && caps.includes('agent.codex.delegate') && caps.includes('terminal.background.v1'),
            panel:caps.includes('agent.panel.v1'),enhanced:cc && caps.includes('agent.claude.panel.v1'),
            thread:null,project:null,binding:null,dir:'',task:null,fork:false,files:[],models:[],commands:[],model:'',effort:'',perm:'',
            ready:true,reading:false,active:false,before:null,tail:null,git:null,readSeq:0,modelSeq:0,echoes:[]};
    }
    const current=p=>page===p;
    const reachable=target=>target.local || !!target.connection;
    function leave(){
        if(!page)return;
        clearInterval(page.sending?.timer);
        rememberPosition(page);
        stashRecovery(page);
        remember();
        stopFollowing();
        page.historyRead?.abort();
        clearTimeout(page.modelTimer);
        tools.close();
        page=null;
    }
    const address=p=>p.thread?[p.target.device,p.provider,p.thread.thread_id]:p.task?[p.target.device,'task',p.task]:['new',p.target.device];

    function enter(p,initial,keepAddress){
        restoreDraft(p,initial);
        ui('items').replaceChildren();
        historyHint(p);
        if(!keepAddress)trail(AGENTS,address(p));
        tools.reset(p);
        layoutPage();
    }
    function open(row,{keepAddress=false}={}){
        leave();
        wanted=null;
        note('');
        const target=agentTarget(row.device), p=page=conversation(target,row.provider);
        p.dir=row.workspace||'';
        p.project=row.project||null;
        p.binding=row.binding||null;
        p.time=row.time;
        if(row.id)p.thread={thread_id:row.id,title:row.title||'',workspace:row.workspace||'',managed:!!row.managed,phase:row.phase};
        if(row.task && (!p.thread || openTask(row.task)))p.task=row.task.id;
        p.title=row.title||'';
        p.ready=false;
        enter(p,undefined,keepAddress);
        ui('log').scrollTop=0;
        const key=viewKey(p), saved=reading.get(key);
        reading.delete(key);
        if(saved)ui('prompt').setSelectionRange(...saved.selection);
        if(saved?.nodes){
            Object.assign(p,saved.history,{loaded:true,ready:false,previewAt:saved.history.checkedAt||Date.now()});
            if(p.tail)delete p.tail.revision;
            ui('items').replaceChildren(...saved.nodes);
            controls();
            ui('log').scrollTop=saved.bottom?ui('log').scrollHeight:saved.top;
            markEnd();
            historyHint(p);
        }
        if(!reachable(target) || row.offline || (!target.local && deviceState(target.device).offline)){
            unreachable(p);
            if(!saved?.nodes)preview(p);
            return;
        }
        if(p.thread && !saved?.nodes && client.supports())p.restoring=preview(p);
        if(p.thread && (!saved?.nodes||!p.cc||!p.tail||!p.enhanced||!p.thread.managed||p.task))read(p,{force:!!saved?.nodes});
        if(p.task)followTask(p,p.task);
        else if(p.thread){follow(p);if(saved?.nodes)p.watch.wake();}
        scheduleModels(p);
        inspectGit(p);
    }
    function unreachable(p){
        stopFollowing();
        p.offline=true;
        note('');
        historyHint(p);
        controls();
    }
    // 成员连接换了代次后，用新连接重新打开同一个会话。没发送的内容不受影响。
    const replaced=(p,target)=>JSON.stringify(p.owner)!==JSON.stringify(agentOwner(target)) ||
        !p.cc && !!p.thread && p.target.sessionScope!==target.sessionScope;
    function reopen(){
        const p=page;
        if(!p || p.sending)return;
        const target=agentTarget(p.target.device);
        if(!devices.has(p.target.device) && !p.target.local){leave();trail(AGENTS,[],true);return layoutPage();}
        if(replaced(p,target)){
            p.invalidated=true;
            leave();
            ui('items').replaceChildren();
            trail(AGENTS,[],true);
            layoutPage();
            WeviarUI.toast('设备或运行账户已变化，请重新选择会话。','warn');
            return;
        }
        if(!reachable(target))return unreachable(p);
        if(p.thread || p.task){
            open({device:p.target.device,provider:p.provider,id:p.thread?.thread_id||'',title:p.title,workspace:p.dir,project:p.project,binding:p.binding,
                managed:p.thread?.managed,task:p.task&&p.active?{id:p.task,phase:'running'}:null},{keepAddress:true});
        }else choosePlace({device:p.target.device,path:p.dir,binding:p.binding,project_id:p.projectId,directory_id:p.directoryId},p);
        // 换连接不会消除原来那次提交的不确定性，也不能让下一次发送绕过核对。
        if(p.unconfirmed){
            page.unconfirmed=p.unconfirmed;
            page.sendError=p.sendError;
            note(p.sendError,true);
        }
        if(p.unsure && p.task){
            page.task=p.task;
            page.unsure=true;
            tools.render(page,{},false);
            layoutPage();
        }
    }

    /* 新建：在哪做、谁来做、能做什么 */
    function start({device,path,binding,provider,model,modelName,effort,perm,text,project_id,directory_id}={}){
        leave();
        note('');
        let place=path?{device:device||LOCAL,path,binding,project_id,directory_id}:null;
        if(!place)place=agentRecents.all().find(row=>(!device||row.device===device) && usable(row)) || places().find(row=>(!device||row.device===device) && row.usable) || {device:device||LOCAL,path:''};
        choosePlace(place,null,{provider,model,modelName,effort,perm});
        enter(page,text);
        feed.loadGroups();
    }
    // 第一次使用还没有记录时，等列表读到后填上最近用过的目录。用户自己选过就不再改。
    function settlePlace(){
        const p=page;
        if(!p || p.thread || p.task || p.dir || p.sending)return;
        const rows=places().filter(row=>row.device===p.target.device && row.usable);
        const row=rows.find(row=>row.last)||rows[0];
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
        Object.assign(p,{dir:place.path||'',binding,projectId:place.project_id,directoryId:place.directory_id,files:from?.files||[],model:want.model??sameAgent?.model??'',modelName:want.modelName??sameAgent?.modelName??'',effort:want.effort??sameAgent?.effort??'',
            perm:want.perm??sameAgent?.perm??(provider==='codex'?'auto':'')});
        if(p.cc)p.project=feed.source(place.device,'claude')?.projects?.find(row=>row.workspace===p.dir)||null;
        const old=from && draftKey(from), key=from && draftKey(p), swapping=old!==key;
        // Keep an in-progress prompt while its author chooses a working
        // folder in this composer. Never carry a restored draft, attachment,
        // project-bound prompt or a prompt across owners/providers.
        const moving=swapping && !from.binding && !from.projectId && !from.thread && !from.task &&
            from.provider===p.provider && JSON.stringify(from.owner)===JSON.stringify(p.owner) &&
            !from.files.length && !from.sending && !from.unconfirmed && !from.otherDraft &&
            !from.restoredDraft && ui('prompt').value && !drafts.get(key)?.files && !readDraft(key);
        if(moving && drafts.get(old)?.text===ui('prompt').value)clearDraft(old);
        if(from && !swapping)p.restoredDraft=from.restoredDraft;
        if(swapping && !moving){stashRecovery(from);remember();}
        if(from){stopFollowing();clearTimeout(from.modelTimer);}
        page=p;
        if(p.projectId && !place.binding){
            p.binding=null;
            p.bindingPending=true;
            feed.loadGroups().then(()=>{
                if(page!==p)return;
                p.bindingPending=false;
                p.binding=bindingOf(place);
                if(!p.binding)note('项目目录已变更或暂时不可用，请重新选择项目或直接选择目录。',true);
                controls();
                drawNew();
                tools.choices(p);
            });
        }
        if(swapping && !moving){
            restoreDraft(p);
            tools.files(p);
        }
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
            if(old){
                old.last=Math.max(old.last||0,row.last||0);
                if(row.binding && row.directory_id===old.directory_id)old.binding=row.binding;
                return;
            }
            out.set(key,{...row,key,usable:usable(row)});
        };
        for(const row of agentRecents.all())add({device:row.device,path:row.path,project_id:row.project_id||'',directory_id:row.directory_id,name:row.name||folderName(row.path),project:row.project_id?row.name:'',last:row.at,provider:row.provider});
        for(const group of feed.groups())for(const dir of group.directories)
            add({device:dir.deviceId,path:dir.project.working_directory,project_id:dir.project.project_id,directory_id:dir.project.directory_id,name:group.name,project:group.name,
                binding:dir.target?{name:group.name,directories:group.directories,project:dir.project}:null,blocked:!dir.target});
        for(const source of feed.sources()){
            const device=source.target.device;
            feed.eachBase(source,row=>{
                if(row.workspace)add({device,path:row.workspace,name:folderName(row.workspace),project:'',last:row.time});
            });
            for(const {workspace:path} of source.projects||[])add({device,path,name:folderName(path),project:'',last:0});
        }
        return [...out.values()].map(row=>row.blocked?{...row,usable:false}:row).sort((a,b)=>(b.last||0)-(a.last||0));
    }

    /* Codex 要在没有 Git 记录的目录里工作时，先说明改动撤不回来。 */
    const bareAccepted=new Set();
    const bareKey=p=>p.target.device+'\n'+p.dir;
    const bare=p=>!p.cc && !!p.provider && !p.binding && !p.projectId && p.git?.git===false && !bareAccepted.has(bareKey(p));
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
        const p=page, thread=!!p && !!(p.thread||p.task||p.sending);
        ui('empty').hidden=!!p || !!wanted;
        ui('opening').hidden=!!p || !wanted;
        ui('fresh').hidden=!p || thread;
        ui('talk').hidden=!thread;
        ui('view').toggleAttribute('data-detail',!!p);
        const box=ui(thread?'box':'fresh-box');
        if(p && ui('composer').parentNode!==box)box.append(ui('status'),ui('composer'));
        if(p){
            setText('agents-subject',p.title||p.thread?.title||(p.thread?'没有标题的会话':folderName(p.dir)+' 里的任务'));
            const origin=homePage()?.origin?.(p.task), project=p.binding?.name;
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
    const codexInput=p=>!p.cc && p.panel && p.active && !p.cancelling && !p.fork &&
        p.task && p.inputTarget?.id===p.task && p.inputTarget;
    function controls(){
        const p=page;
        if(!p)return;
        const fresh=!p.thread&&!p.task, submitting=!!p.sending;
        const stuck=!p.provider?'这台设备上还不能用 Codex 或 Claude Code':p.offline?'这台设备现在连不上':!p.canSend?'这台设备上的 '+p.label+' 只能查看历史':'';
        const live=codexInput(p), drafting=!p.cc && !live && (p.active||p.running||p.receipt);
        const ways=(tools.can.mention(p)?'@ 引用文件，':'')+'/ 选择命令';
        const placeholder=stuck||(fresh?'描述要做的事。'+ways:p.fork?'新会话会带上到这里为止的内容':p.active&&(p.cc||live)?p.pending?'可以先排队，或回答上面的问题':'可以先排队，也可以立即引导正在做的事':'继续这个会话。'+ways);
        ui('prompt').placeholder=submitting?'正在发送，可以先写下一条':drafting?'可以先写草稿，这一轮结束后再发送':placeholder;
        ui('prompt').disabled=!!stuck && !p.offline;
        const blocked=!!stuck || !!drafting || submitting || (!live && ((fresh && !!p.projectId && !p.binding) || (!fresh && (!p.ready||p.reading)) || !p.dir || bare(p)));
        // A validated live turn can accept input even when its log is unavailable.
        ui('send').disabled=blocked || !!p.previewAt && !live || !!p.syncError && !!p.active;
        const how=p.bindingPending?'正在核对目录…':submitting?'正在发送…':drafting?'这一轮结束后再发送':p.active?'排队发送':'发送';
        setText('agents-send-text',how);
        ui('send').title=how;
        ui('steer').disabled=ui('send').disabled || !!p.pending;
        ui('add').disabled=!!stuck || submitting;
        ui('file').accept=p.cc?'':'image/png,image/webp,image/jpeg';
        const confirmed=p.cc?p.confirmedSession===p.thread?.thread_id:p.task && p.confirmedTask===p.task;
        ui('stop').disabled=submitting || !!p.cancelling || p.offline || !confirmed || !!p.syncError;
        drawSend(p);
        ui('bare').hidden=!!live || !bare(p);
        for(const name of ['place','who','can'])ui(name).disabled=submitting;
        if(live)ui('who').disabled=ui('can').disabled=true;
        // 新建时下面一行写在哪做，已有会话的设备和目录在标题里。
        ui('under').hidden=!fresh || submitting;
        ui('delegate').hidden=!WeviarUI.assistantReady();
        const project=p.binding?.name, branch=p.git?.branch||'';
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
        const state=p.offline?['离线','none']:p.syncError?['同步中断','warn']:p.pending?['等你确认','warn']:submitting?['正在发送','busy']:p.active||p.running?['处理中','busy']:p.outcome||null;
        updateList('agents-phase',state,()=>state?[badge(...state)]:[]);
        ui('rename').hidden=ui('console').hidden=ui('end').hidden=!p.cc;
        ui('rename').disabled=ui('end').disabled=!p.thread || !p.project || p.offline || !!p.previewAt;
        ui('console').disabled=!canOpenClaude(findPeer(p.target.device),p.target.local);
        ui('fork').disabled=submitting || !!p.previewAt || !p.thread || !p.canSend || p.offline || p.fork || (!p.cc && p.active);
        ui('reload').disabled=p.reading || submitting || p.offline;
        ui('browse').disabled=ui('shell').disabled=!p.dir || p.offline;
        ui('hand').hidden=!WeviarUI.assistantReady();
        ui('older').hidden=!p.before;
        ui('older').disabled=p.reading || submitting || p.offline || !!p.previewAt;
        historyHint(p);
    }
    // 正在做事又没写内容时，发送的位置换成停止。
    function nextPrompt(p){
        const s=p?.suggestion;
        if(!s?.turn_id || typeof s.text!=='string' || !s.text.trim() || s.text.length>4096 ||
           p.dismissedSuggestion===s.turn_id || !p.loaded || !p.thread || !p.ready || !p.canSend ||
           p.previewAt || p.offline || p.syncError || p.historyError || p.sendError || p.unconfirmed ||
           p.unsure || p.active || p.running || p.sending || p.pending || p.queued || p.fork ||
           p.cancelling || p.receipt || p.files.length || p.otherDraft || p.composing ||
           ui('prompt').value || ui('send').disabled)return null;
        return s;
    }
    function drawSuggestion(p){
        const node=ui('suggestion'), s=nextPrompt(p);
        node.hidden=!s;
        if(node.firstElementChild.textContent!==(s?.text||'')){
            node.firstElementChild.textContent=s?.text||'';
            node.title=s?'填入建议，编辑后再发送 · '+s.text:'';
        }
    }
    function useSuggestion(dismiss=false){
        const p=page, s=nextPrompt(p), input=ui('prompt');
        if(!s || ui('suggestion').hidden || !ui('chooser').hidden)return false;
        p.dismissedSuggestion=s.turn_id;
        if(!dismiss){
            input.value=s.text;
            input.dispatchEvent(new Event('input',{bubbles:true}));
            input.focus({preventScroll:true});
            input.setSelectionRange(input.value.length,input.value.length);
            remember();
        }
        drawSuggestion(p);
        return true;
    }
    function drawSend(p){
        drawSuggestion(p);
        const empty=!ui('prompt').value.trim() && !p.files.length, busy=p.active && (p.cc||!!p.task);
        ui('stop').hidden=!busy;
        const canGuide=p.cc || !!codexInput(p);
        ui('send').hidden=busy && (empty || !canGuide);
        ui('send').toggleAttribute('data-empty',empty);
        ui('steer').hidden=!(canGuide && p.active && !p.pending) || empty || !!p.sending;
    }
    function drawOptions(p){
        const tags=[];
        if(p.otherDraft)tags.push([p.otherDraft.original?'取回上一条':'切回下一条草稿',null,()=>{
            if(p.sending)return;
            const field=ui('prompt'), restore=p.otherDraft;
            p.otherDraft=field.value||p.files.length?{text:field.value,files:p.files,original:!restore.original,attempt:drafts.get(draftKey(p))?.attempt}:null;
            field.value=restore.text;
            p.files=restore.files;
            p.recall=0;
            tools.files(p);
            remember();
            if(restore.attempt)draftFor(draftKey(p)).attempt=restore.attempt;
            controls();
            field.focus({preventScroll:true});
        }]);
        if(p.fork)tags.push(['分出新会话',()=>{if(!p.sending){p.fork=false;controls();}}]);
        if(p.queued)tags.push(['已排队 '+p.queued+' 条']);
        if(p.unconfirmed?.query)tags.push(['核对结果',null,()=>checkCodexInput(p)]);
        updateList('agents-options',[draftKey(p),tags.map(([text])=>text)],()=>tags.map(([text,drop,swap])=>{
            if(swap)return button(text,swap,'btn plain');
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
    const VIEW='weviar.sessions.view', view={state:'',by:'time',devices:new Set(),agents:new Set()};
    const groupBy=WeviarUI.prefs.load(VIEW)?.by;
    if(['time','project','device'].includes(groupBy))view.by=groupBy;
    let items=new Map();
    function dayGroup(time,start){
        const days=Math.ceil((start-time)/86400000);
        return days<=0?'今天':days===1?'昨天':days<7?'7 天内':days<30?'30 天内':'更早';
    }
    function drawList(){
        if(!shown)return;
        // A directory can have a project label without granting the
        // conversation access to other project directories.
        const directories=new Map();
        for(const group of feed.groups())for(const dir of group.directories){
            if(!dir.target)continue;
            const key=JSON.stringify([dir.deviceId,dir.project.working_directory]);
            directories.set(key,directories.has(key)?null:group.name);
        }
        const groups=new Map(), counts={wait:0,busy:0}, now=Date.now(), start=new Date(now).setHours(0,0,0,0);
        for(const row of feed.rows()){
            if(view.devices.size&&!view.devices.has(row.device) || view.agents.size&&!view.agents.has(row.provider))continue;
            const state=sessionState(row), kind=state?.[1]==='warn'?'wait':state?.[1]==='busy'?'busy':'';
            if(kind)counts[kind]++;
            if(view.state && kind!==view.state)continue;
            const device=deviceName(row.device), directory=directories.size && directories.get(JSON.stringify([row.device,row.workspace]));
            const name=view.by==='device'?device:view.by==='project'?row.binding?.name||directory||'没有关联项目':dayGroup(row.time,start);
            const place=row.binding?.name||(directory?directory+' 目录':folderName(row.workspace));
            if(!groups.has(name))groups.set(name,[]);
            groups.get(name).push({row,state,device,place});
        }
        for(const control of ui('states').children){
            const {state}=control.dataset, count=counts[state];
            control.setAttribute('aria-pressed',String(state===view.state));
            const text={'':'全部',wait:'等你确认',busy:'处理中'}[state]+(count?' '+count:'');
            if(control.textContent!==text)control.textContent=text;
        }
        const next=new Map();
        for(const [name,list] of groups){
            const heading='g/'+name;
            next.set(heading,items.get(heading)||create('p',name,'group'));
            for(const {row,state,device,place} of list){
                const when=state||row.offline?'':WeviarUI.when(row.time,now);
                const node=items.get(row.key)||link('','item');
                next.set(row.key,node);
                const stamp=JSON.stringify([row.title,row.label,row.workspace,place,state,when,device,row.offline,row.id]);
                if(node.stamp===stamp)continue;
                node.stamp=stamp;
                node.href=sessionHref(row);
                node.dataset.key=row.key;
                node.title=[row.title,device,row.workspace].filter(Boolean).join('\n');
                node.replaceChildren(WeviarUI.thread(colorKey(row.device)),make('span','cut',create('b',row.title||'没有标题的会话'),create('br'),make('span','meta item-at',agentMark(row.provider),create('span',row.label+'，','sr'),place)),
                    state?badge(...state):create('span',row.offline?'离线':when,'meta'));
            }
        }
        items=next;
        WeviarUI.placeChildren(ui('list'),items.values());
        const status=feed.status(), lines=[];
        if(status.previewAt)lines.push('已显示 '+syncTime(status.previewAt)+' 的记录。');
        if(status.loading.length)lines.push('正在读取 '+[...new Set(status.loading)].join('、')+'…');
        // 同一种 Agent 的几台设备合在一起写。
        const failed=new Map();
        for(const {device,label} of status.failed)failed.set(label,[...(failed.get(label)||[]),device]);
        if(failed.size)lines.push('没有读到 '+[...failed].map(([label,names])=>names.join('、')+(label?' 的 '+label:'')).join('，以及 ')+(groups.size?'，下面是上次的结果。':'。'));
        if(!groups.size && !status.loading.length && !status.failed.length)lines.push(!status.any?'还没有可用的 Codex 或 Claude Code。在设备页的「设置」里安装。':ui('search').value||view.state||view.devices.size||view.agents.size?'没有符合条件的会话。':'还没有会话。');
        setText('agents-notice',lines.join(''));
        ui('notice').hidden=!lines.length;
        ui('notice').title=status.failed.map(row=>row.name+'：'+row.error).join('\n');
        updateList('agents-retries',status.failed,()=>status.failed.map(row=>
            make('div','meta',create('span',row.name+' · '+row.error.slice(0,140)),
                btn('重试',()=>feed.refresh(true,row.target,row.provider),'plain'))));
        ui('retries').hidden=!status.failed.length;
        ui('more').hidden=!status.more || !!view.state;
        markList();
        drawTags();
    }
    function markList(){
        const key=page?.thread||page?.task?draftKey(page):'';
        const selected=items.get(key), old=ui('list').querySelector('[aria-current="page"]');
        if(old!==selected){
            if(old)setCurrent(old,false);
            if(selected)setCurrent(selected,true);
        }
        setCurrent(ui('new'),!!page && !page.thread && !page.task);
    }
    function drawTags(){
        const tags=[...[...view.devices].map(id=>['device/'+id,deviceName(id),()=>view.devices.delete(id),id]),...[...view.agents].map(id=>['agent/'+id,names[id],()=>view.agents.delete(id)]),
            ...(feed.archived?[['old','已归档',()=>feed.setArchived(false)]]:[])];
        ui('tags').hidden=!tags.length;
        ui('filter').toggleAttribute('data-on',!!tags.length);
        updateList('agents-tags',tags.map(([key,name])=>[key,name]),()=>tags.map(([,name,drop,device])=>{
            const x=button('',()=>{drop();drawList();drawFilters();});
            x.append(icon('x'));
            x.setAttribute('aria-label','取消筛选 '+name);
            return make('span','tag',device?deviceTag(device):name,x);
        }));
    }
    let cacheEnabled;
    async function cacheSetting(enabled){
        try{
            const result=await request({action:'session-cache',enabled});
            cacheEnabled=result.enabled;
            if(enabled!==undefined){
                client.forget();reading.clear();
                WeviarUI.toast(enabled?'已开启会话快照':'已关闭并清除本机快照','good');
            }
        }catch(e){WeviarUI.toast(e.message,'warn');cacheEnabled=null;}
        drawFilters();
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
            const item=button(label,()=>{
                view.by=key;
                WeviarUI.prefs.save(VIEW,{by:key});
                drawList();drawFilters();
            });
            item.setAttribute('aria-pressed',String(view.by===key));
            item.dataset.key=key;
            return item;
        }));
        const ids=[...new Set(feed.sources().map(source=>source.target.device))];
        if(client.supports() && cacheEnabled===undefined){cacheEnabled=null;cacheSetting();}
        const reread=btn('重新读取会话列表',()=>{feed.refresh(true);feed.loadGroups(true);});
        ui('filters').replaceChildren(create('h3','分组方式'),seg,create('h3','设备'),...ids.map(id=>check(deviceTag(id),view.devices.has(id),flag(view.devices,id))),
            create('h3','Agent'),...Object.entries(names).map(([id,name])=>check(name,view.agents.has(id),flag(view.agents,id))),
            create('h3','范围'),check('包括 Codex 已归档的会话',feed.archived,feed.setArchived),
            ...(typeof cacheEnabled==='boolean'?[check('保存近期快照，关闭时清除',cacheEnabled,cacheSetting)]:[]),reread);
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
            const {role,text}=message, tag=role==='user'&&wrapped(text), joined=previous===role;
            previous=role;
            if(tag)return make('details','said sub said-context',create('summary','附带的信息：'+tag),create('pre',text,'code'));
            if(role==='user'){
                const node=make('div','said',text==='[图片]'?make('div','line sub',icon('image'),'图片'):create('div',text,'said-text'));
                node.dataset.me='';
                node.toggleAttribute('data-joined',joined && text==='[图片]');
                return node;
            }
            const node=make('div','said',joined?null:create('p',p.label,'sr'),renderAgentMarkdown(text));
            node.toggleAttribute('data-joined',joined);
            return node;
        });
    }
    const nearEnd=()=>{const log=ui('log');return log.scrollHeight-log.scrollTop-log.clientHeight<6;};
    const toEnd=()=>{const log=ui('log');log.scrollTop=log.scrollHeight;markEnd();};
    function markEnd(added=false){
        const button=ui('latest');
        button.hidden=nearEnd();
        if(page)page.atEnd=button.hidden;
        if(button.hidden || added===true)setText('agents-latest',button.hidden?'回到最新':'有新消息 · 回到最新');
    }
    // The bubble is local until the write returns. Keep the draft intact until
    // that point, including on blur or navigation during attachment encoding.
    function beginSend(p,text,steering){
        if(p.suggestion)p.dismissedSuggestion=p.suggestion.turn_id;
        p.suggestion=null;
        p.predictionPending=false;
        const input=ui('prompt'), items=ui('items'), status=make('div','said-status');
        status.setAttribute('role','status');
        const node=make('div','said',text?create('div',text,'said-text'):null,
            ...p.files.map(file=>make('div','line sub',icon('file'),create('span',file.name,'cut'))),status);
        node.dataset.me='';
        const draft=input.value, started=Date.now();
        let phase=p.files.length?'正在读取附件':'正在发送';
        const show=(label,tone)=>{
            if(status.textContent!==label)status.replaceChildren(badge(label,tone));
        };
        const progress=label=>{
            phase=label;
            const seconds=Math.floor((Date.now()-started)/1000);
            show(phase+(seconds>=2?' · '+seconds+' 秒':''),'busy');
        };
        const timer=setInterval(()=>progress(phase),1000);
        const key=draftKey(p);
        const pending=p.sending={draft,timer,key,attachments:[...p.files]};
        p.controlsKey=undefined;
        delete p.uncertainAttempt;
        p.recall=0;
        remember();
        input.value='';
        tools.close();
        p.sendError='';
        note('');
        progress(phase);
        items.querySelector(':scope>.sub:not(.said)')?.remove();
        // Keep the already visible reply above the tentative bubble. On rejection
        // return it to the stream, where the next delta can still extend it.
        const previous=steering && p.partial && ui('partial').firstElementChild;
        if(previous)items.append(previous);
        items.append(node);
        layoutPage();
        ui('files').hidden=true;
        input.focus({preventScroll:true});
        toEnd();
        return {progress,acceptAway(){
            clearInterval(timer);
            const saved=recoveries.get(recoveryKey(p));
            for(const holder of [saved,page]){
                if(!holder)continue;
                if(holder.otherDraft?.attempt===pending){
                    delete holder.otherDraft;
                    if(holder===page)drawOptions(page);
                }
                if(holder.uncertainAttempt===pending && !holder.sending){
                    delete holder.uncertainAttempt;
                    holder.unconfirmed=null;
                    holder.sendError='';
                    if(holder===page)note('');
                }
            }
            if(drafts.get(key)?.attempt!==pending)return;
            const reopen=page && !page.sending && draftKey(page)===key;
            if(reopen && !ownsDraft(pending,input.value,page.files))return;
            clearDraft(key);
            if(reopen){
                input.value='';
                page.files=[];
                tools.files(page);
                layoutPage();
            }
        },accept(label){
            clearInterval(timer);
            p.sending=null;
            clearDraft(key);
            p.files=[];
            show(label,'none');
            if(previous){
                previous.dataset.codexBefore='';
                p.stream=null;
                p.partial='';
            }
            return {node,show,text};
        },rollback(){
            clearInterval(timer);
            if(!current(p) || !p.sending)return;
            p.sending=null;
            if(previous)ui('partial').append(previous);
            node.remove();
            if(input.value && input.value!==draft){
                // 发送失败时，下一条可能已经写到一半。两份内容各自保留，附件跟随原文。
                p.otherDraft={text:draft,files:p.files,original:true};
                p.files=[];
            }else input.value=draft;
            tools.files(p);
            remember();
            layoutPage();
        }};
    }
    // 原生历史只返回最新一页。用轮次编号对齐滑动窗口，已经翻到的记录留在原处。
    function historyRows(p,result,background){
        const items=ui('items'), previous=p.recent||[];
        const next=result.turns.flatMap(turn=>turn.messages.map((message,i)=>({
            key:turn.id?turn.id+'/'+i:null,message
        })));
        const same=(a,b)=>a.message.role===b.message.role && a.message.text===b.message.text;
        const updating=background && !result.reset && previous.length && previous[0].node.parentNode===items &&
            (!p.cc || p.tail?.source===result.tail?.source);
        // 没有轮次编号的设备只在新旧页有共同内容时拼接。
        const start=updating && next.length?previous.findIndex(old=>next[0].key?
            old.key===next[0].key:same(old,next[0])):-1;
        let keep=0;
        if(start>=0){
            while(keep<next.length && previous[start+keep] && same(previous[start+keep],next[keep]) &&
                previous[start+keep].key===next[keep].key){
                next[keep].node=previous[start+keep].node;
                keep++;
            }
            for(const old of previous.slice(start+keep))old.node.remove();
        }else{
            items.replaceChildren();
            p.before=result.next_cursor;
            p.paged=false;
        }
        const nodes=messageNodes(p,next.slice(keep).map(entry=>entry.message),next[keep-1]?.message.role);
        nodes.forEach((node,i)=>next[keep+i].node=node);
        if(p.cc && p.echoes.length)for(const entry of next.slice(keep))reconcile(p,entry.message);
        if(!p.cc)items.querySelectorAll('[data-codex-input],[data-codex-before]').forEach(node=>node.remove());
        items.append(...nodes,...p.echoes.map(e=>e.node));
        p.recent=next;
        if(p.cc){
            p.tail=result.tail;
            const last=next.at(-1)?.message;
            p.lastAssistant=last?.role==='assistant'?last.text:null;
        }
        if(!items.childElementCount)items.append(create('p','这个会话还没有可以显示的内容。','sub'));
        return nodes.length>0;
    }
    async function read(p,{older=false,force=false,background=false}={}){
        const thread=p.thread;
        if(!thread || p.sending || p.reading)return;
        const ticket=++p.readSeq, valid=()=>current(p)&&p.readSeq===ticket, cursor=older?p.before:undefined;
        p.historyRead?.abort();
        p.historyRead=new AbortController();
        if(!background){
            p.reading=true;
            controls();
            if(!ui('items').childElementCount && !p.sendError)note('正在读取…');
        }
        try{
            if(p.cc && !p.project)throw Error('没有找到这个会话所在的目录，请从列表里重新打开。');
            if(p.restoring){
                await p.restoring;
                p.restoring=null;
                if(!valid())return;
            }
            const result=await client.history(p,thread,cursor,force);
            if(suspended && current(p))await suspended;
            if(!valid())return;
            if(result.thread.thread_id!==thread.thread_id || (p.account && result.owner_account!==p.account) ||
                (thread.workspace && result.thread.workspace!==thread.workspace))throw Error('运行账户或工作目录已经变化，请从列表里重新打开。');
            const prepend=older && !result.reset, turns=JSON.stringify(result.turns);
            if(!prepend && !p.cc && p.task && p.active){
                // thread/turns/list can lag behind the accepted input. A stale page
                // must not remove the submission, the reply or the guide itself.
                if(p.submission && p.inputTurn && !result.turns.some(t=>t.id===p.inputTurn && t.messages.some(m=>m.role==='user')))return;
                if(p.waitingGuide && !codexGuideRecorded(p.waitingGuide,result.turns))return;
            }
            p.historyError='';
            p.historyPermanent=false;
            if(!prepend){
                p.historyWarning=result.warning||'';
                p.checkedAt=Date.now();
            }
            // 任务回执可能快于原生索引。不要用空页或提交前的旧记录抹掉已返回的答复。
            if(!prepend && p.receipt && (turns===p.receipt.previous || !result.turns.some(t=>t.messages.length))){
                note('任务已完成，正在等待原生会话记录。');
                return;
            }
            if(!prepend && !p.cc){
                const last=result.turns.at(-1);
                p.suggestion=last?.status==='completed' && last.id===result.suggestion?.turn_id ? result.suggestion : null;
                p.predictionPending=result.prediction_pending===true;
                drawSuggestion(p);
            }
            if(background && p.loaded && !p.previewAt && !result.reset && p.latest===turns && !p.echoes.length &&
                result.thread.status===thread.status && result.thread.title===thread.title &&
                (!p.cc || p.tail?.source===result.tail?.source && p.tail?.after===result.tail?.after))return true;
            p.account=result.owner_account;
            if(!prepend)p.thread={...thread,status:result.thread.status,workspace:result.thread.workspace||'',title:result.thread.title||thread.title};
            if(p.thread.title)p.title=p.thread.title;
            const known=p.dir;
            p.dir=p.thread.workspace||p.dir;
            const items=ui('items'), log=ui('log'), height=log.scrollHeight, top=log.scrollTop, end=nearEnd();
            const keepPosition=background || !!p.receipt || !!p.previewAt || !!p.task && !!p.recent?.length;
            if(!prepend){
                if(p.previewAt && !p.loaded)p.before=result.next_cursor;
                p.previewAt=null;
            }
            let added=false;
            if(prepend){
                items.prepend(...messageNodes(p,result.turns.flatMap(turn=>turn.messages)));
                p.before=result.next_cursor;
                p.paged=true;
            }else{
                added=historyRows(p,result,keepPosition);
                p.waitingGuide=null;
                if(!p.cc && p.active && p.progress)renderCodexProgress(p);
                p.receipt?.node.remove();
                p.submission?.node.remove();
                p.submission=p.receipt=null;
                p.latest=turns;
                p.loaded=true;
                p.running=!p.cc && (result.turns.at(-1)?.status==='inProgress' || result.thread.status==='active');
            }
            // 翻看更早的内容时保持阅读位置，后台更新时只有停在底部才跟随。
            log.scrollTop=prepend?top+log.scrollHeight-height:keepPosition&&!end?top:log.scrollHeight;
            markEnd(added);
            p.ready=!!p.thread.workspace && !p.running && !p.receipt;
            if(!p.sendError)note(!p.thread.workspace?'这个会话没有记录工作目录，只能查看。':p.running&&!p.task?'这个会话正在别处进行，可以先写下一条草稿。':'');
            layoutPage();
            if(p.dir!==known){scheduleModels(p);inspectGit(p);}
            return true;
        }catch(error){
            if(!valid())return;
            p.retryHistoryAt=Date.now();
            p.failedOlder=older;
            p.historyPermanent=/超过显示上限|单轮消息超过|原生历史响应过大|原生响应异常或过大|运行账户或工作目录|不支持 thread/.test(error.message);
            p.historyError=(older?'更早的记录读取失败。':'正文读取失败。')+
                (error.name==='TimeoutError'?'等待设备超时。':error.message);
            if(!older&&!p.loaded)p.ready=false;
            if(!p.sendError && !background)note('');
            if(background && !p.historyPermanent)throw error;
        }finally{
            if(valid()){
                if(!background)p.reading=false;
                if(!older)p.retryHistoryAt=Date.now();
                controls();
            }
        }
    }

    /* 运行状态属于任务，读取的生命周期属于当前页面。只跟随一个会话；
       每次读取结束后再安排下一次。切页、手动刷新和连接换代都会撤销旧的跟随。 */
    function stopFollowing(){
        if(!page)return;
        clearTimeout(page.watch?.timer);
        page.watch=null;
        page.liveRead?.abort();
    }
    function watch(p,step,delay=0,independent=false){
        stopFollowing();
        const watcher=p.watch={wake:()=>schedule(0),resume:()=>schedule(Math.max(0,watcher.due-Date.now()))};
        p.liveRead=new AbortController();
        const valid=()=>current(p) && p.watch===watcher && !p.offline;
        let busy=false, again=false, failures=0;
        function schedule(ms){
            if(!valid())return;
            clearTimeout(watcher.timer);
            if(busy){again=true;return;}
            watcher.due=Date.now()+(ms||0);
            if(suspended || document.hidden)return;
            if(ms!=null)watcher.timer=setTimeout(tick,ms);
        }
        async function tick(){
            if(!valid() || suspended || document.hidden)return;
            if((!independent && p.reading) || p.sending)return schedule(200);
            busy=true;
            let next;
            try{
                next=await step(valid);
                if(!valid())return;
                if(p.syncError){
                    if(ui('status').textContent===p.syncError)note(p.sendError||'',!!p.sendError);
                    p.syncError='';
                    controls();
                }
                failures=0;
            }catch(error){
                if(!valid())return;
                next=Math.min(15000,750*2**Math.min(failures++,5));
                p.syncError='更新中断，正在重试。'+error.message;
                if(!p.sendError)note(p.syncError,true);
                controls();
            }finally{
                busy=false;
                if(valid()){
                    if(next==null)stopFollowing();
                    else schedule(again?0:next);
                }
                again=false;
            }
        }
        schedule(delay);
    }

    // 协作台或外部 CLI 写原生日志时，任务状态和 revision 都可能不变。
    // 先补读收尾几次，随后降低频率。空闲期间不再等待状态通知。
    function follow(p,sent=false){
        if(!p.thread)return;
        const live=p.cc && p.thread.managed && p.enhanced;
        const ref=p.cc?{id:p.project?.id,session:p.thread.thread_id}:null;
        const historyDelay=()=>p.predictionPending?1400:p.running || p.active?1800:p.cc?5000:10000;
        let idle=0, previous, initial=!live && !sent && p.reading, lastHistory=0;
        if(sent){p.loaded=true;p.active=true;controls();}
        watch(p,async valid=>{
            if(!live){
                if(p.historyPermanent)return null;
                if(initial){
                    initial=false;
                    if(p.loaded && !p.active && !p.thread.managed)return historyDelay();
                }
                // 原生 Codex、非托管 Claude 和旧节点没有增量接口。
                // 旧节点启动的会话还要读运行状态，以便切换排队与停止。
                if(p.cc && p.thread.managed && !p.enhanced){
                    const state=await client.invoke(p,'state',ref,true);
                    if(!valid())return;
                    if(state.session_id!==ref.session)throw Error('Claude Code 会话已变化，请重新打开。');
                    p.confirmedSession=ref.session;
                    p.active=workingPhases.includes(state.phase) || waitingPhases.includes(state.phase) || state.phase==='queued';
                    feed.updateClaude(p,state.phase);
                    controls();
                }
                await read(p,{force:true,background:true});
                if(p.receipt)return 1500;
                if(live)return 0;
                return historyDelay();
            }

            // A managed session can be asking for input while the log reader is still busy.
            const statusOnly=!p.loaded || p.reading;
            if(!p.loaded && !p.reading && !p.historyPermanent && Date.now()-(p.retryHistoryAt||0)>5000)
                read(p,{force:true});
            const cursor=p.tail;
            const result=await client.invoke(p,'live',statusOnly?ref:{...ref,after:0,...cursor},true);
            if(suspended && valid())await suspended;
            if(!valid())return;
            if(result.session_id!==ref.session)throw Error('Claude Code 会话已变化，请重新打开。');
            p.confirmedSession=ref.session;
            if(!statusOnly && (p.tail!==cursor || p.reading))return 100;
            const {phase}=result, tail=statusOnly?null:result.tail, wasActive=p.active;
            if(p.previewAt && tail?.source){
                p.previewAt=null;p.checkedAt=Date.now();p.ready=!!p.dir;
                historyHint(p);
            }
            const active=workingPhases.includes(phase) || waitingPhases.includes(phase) ||
                phase==='queued' || !!result.pending?.length || (phase==='idle' && result.queued>0);
            p.active=active;
            p.queued=result.queued||0;
            p.suggestion=phase==='idle' && !active && !p.queued && !result.failed_input ? result.suggestion : null;
            drawSuggestion(p);
            if(phase)feed.updateClaude(p,result.pending?.length?'waiting_input':phase,!!cursor && !tail?.reset && !!tail?.messages?.length);
            for(const echo of p.echoes){
                if(result.delivered_id===echo.id)echo.show('已送达','good');
                else if(result.queued_ids?.includes(echo.id))echo.show('已排队','none');
                else if(result.failed_input?.id===echo.id)echo.show(result.failed_input.error,'bad');
            }
            if(result.mode)p.mode=result.mode;
            if(result.model)p.currentModel=result.model;
            if(result.effort)p.currentEffort=result.effort;
            if(tail?.source && Number.isSafeInteger(tail.after)){
                const more=tail.more && (!cursor || tail.after>cursor.after || tail.source!==cursor.source);
                if(tail.reset || tail.messages?.length){
                    append(p,tail);
                    p.tailChanged=true;
                }
                p.tail={source:tail.source,after:tail.after,revision:active && !more?result.revision:undefined};
                if(more)return 0;
            }else if(!statusOnly && ((!tail && (Date.now()-lastHistory>=4000 || result.tools?.[0]?.id!==p.live?.tools?.[0]?.id)) ||
                (!active && (wasActive || p.echoes.length)))){
                // 老版本可能只返回临时文字。保留已读的分页，直接核对原生记录。
                await read(p,{force:true,background:true});
                if(!valid())return;
                lastHistory=Date.now();
            }
            // 只有外部日志变化时，不重建审批、工具区和输入框。
            const {tail:ignored,revision,...view}=result;
            if(view.partial && p.lastAssistant===view.partial)view.partial='';
            const key=JSON.stringify([active,view]);
            if(previous!==key){
                tools.render(p,view,active);
                previous=key;
            }
            if(active){
                idle=0;
                return result.pending?.length?1000:p.tail?.revision!=null?100:600;
            }
            if(phase==='error' && !p.sendError)note(result.error || 'Claude Code 异常停止。请先在协作台核对。',true);
            if(p.tailChanged && client.supports() && !statusOnly){
                // Refresh the bounded display page. The live route also carries approval details.
                p.tailChanged=false;
                client.invoke(p,'messages',ref).catch(()=>{p.tailChanged=true;});
            }
            if(wasActive)feed.refresh(false,p.target.device);
            return [750,1800][idle++]||5000;
        },sent?0:p.reading?150:live?0:historyDelay(),live);
    }
    function reconcile(p,message){
        if(message.role!=='user' || !p.echoes.length)return;
        const index=p.echoes.findIndex(e=>message.input_id?e.id===message.input_id:
            (e.text.trim()||'[图片]')===message.text.trim());
        if(index>=0)p.echoes.splice(index,1)[0].node.remove();
    }
    function append(p,tail){
        const items=ui('items'), end=nearEnd();
        if(tail.reset){
            items.replaceChildren();
            p.paged=false;
            p.recent=null;
            p.lastAssistant=null;
            p.before=tail.before>0?{before:tail.before,source:tail.source}:null;
            ui('older').hidden=!p.before;
        }
        for(const message of tail.messages){
            p.lastAssistant=message.role==='assistant'?message.text:null;
            items.querySelector(':scope>.sub:not(.said)')?.remove();
            reconcile(p,message);
            const last=items.lastElementChild;
            items.append(...messageNodes(p,[message],!last?'':last.hasAttribute('data-me')?'user':'assistant'));
        }
        if(tail.reset)items.append(...p.echoes.map(e=>e.node));
        if(end)toEnd();else markEnd(tail.messages.length>0);
    }

    /* Codex：按任务编号跟随。结果未知时只查询原任务。 */
    function renderCodexProgress(p){
        const value=p.progress;
        const partial=codexStreamText(value,p.recent,p.lastGuide);
        tools.render(p,{...value,partial},p.active);
    }
    function syncTaskHistory(p){
        if(!p.active || !p.thread || p.reading || p.historyPermanent || p.sending || p.pollingHistory)return;
        if(p.submission && !p.inputTurn)return;
        const delay=!p.loaded || p.previewAt || p.waitingGuide || p.historyError || p.partial?5000:15000;
        if(!p.needHistory && Date.now()-(p.retryHistoryAt||0)<delay)return;
        p.needHistory=false;
        const ticket=p.pollingHistory={};
        read(p,{force:true,background:!!p.loaded})
            .catch(()=>{ /* read reports the failure independently of task progress. */ })
            .finally(()=>{if(p.pollingHistory===ticket)p.pollingHistory=null;});
    }
    function followTask(p,id,initial){
        const checking=p.unsure;
        p.active=true;
        controls();
        let first=true;
        watch(p,async valid=>{
            try{
                const task=first && initial?.phase==='complete' && initial.codex_session_id?initial:await client.task(p,id,!first);
                first=false;
                if(suspended && valid())await suspended;
                if(!valid() || p.task!==id)return;
                if(p.thread && !p.submission && task.codex_session_id && p.thread.thread_id!==task.codex_session_id)
                    throw Error('任务关联的会话已变化，请重新打开。');
                p.confirmedTask=id;
                p.unsure=false;
                p.dir||=task.cwd||task.workspace||'';
                p.submission?.show(task.phase==='queued'?'已排队':task.phase==='unknown'?'待核对':'已送达',task.phase==='unknown'?'warn':task.phase==='queued'?'none':'good');
                p.active=openTask(task);
                const live=['running','waiting_input'].includes(task.phase) && !task.cancel_requested && task.live_input;
                const previous=p.inputTurn;
                p.inputTarget=live?.turn_id && live.thread_id===task.codex_session_id ?
                    {id,thread_id:live.thread_id,turn_id:live.turn_id}:null;
                if(p.inputTarget){
                    p.inputTurn=live.turn_id;
                    p.queued=live.queued.length;
                    for(const echo of p.echoes){
                        if(!live.queued.includes(echo.id))echo.show('已送达','good');
                    }
                }else if(!p.active){
                    p.queued=0;
                    if(task.phase!=='complete'){
                        for(const echo of p.echoes)echo.show('未确认送达','warn');
                        p.echoes=[];
                    }
                }
                if(p.active && task.codex_session_id && p.thread?.thread_id!==task.codex_session_id){
                    const key=draftKey(p);
                    p.thread={thread_id:task.codex_session_id,workspace:p.dir,title:p.title||''};
                    p.before=null;
                    p.loaded=false;
                    p.needHistory=true;
                    if(key!==draftKey(p)){clearDraft(key);remember();}
                }
                // Only the current worker may supply actionable prompts. History and
                // saved snapshots can contain the same questions long after expiry.
                const prompts=p.inputTarget ? (live.prompts||[]).map(group=>({
                    id:group.id, async:true, blocking:false, target:p.inputTarget,
                    questions:group.questions.map((q,i)=>({id:String(i),question:q.title,
                        options:q.options.map(label=>({label})),isOther:true}))
                })) : [];
                p.progress={...task.progress,pending:task.cancel_requested?[]:[...(task.pending||[]),...prompts],cancel_requested:task.cancel_requested};
                renderCodexProgress(p);
                if(previous && p.inputTurn!==previous && p.inputTarget){
                    p.waitingGuide=p.lastGuide=null;
                    p.echoes=p.echoes.filter(e=>{
                        if(live.queued.includes(e.id))return true;
                        e.node.remove();
                        return false;
                    });
                    client.clear();
                    p.needHistory=true;
                }
                if(task.phase==='complete' && task.codex_session_id)return finish(p,task,!!initial);
                syncTaskHistory(p);
                const output=task.result?.content?.map(part=>part.text).filter(Boolean).join('\n\n')||task.error;
                if(output && !p.thread){
                    ui('items').querySelectorAll('[data-output]').forEach(node=>node.remove());
                    const node=messageNodes(p,[{role:'assistant',text:output}])[0];
                    node.dataset.output='';
                    ui('items').append(node);
                }
                p.outcome={error:['失败','error'],cancelled:['已停止','none'],unknown:['待核对','warn']}[task.phase]||null;
                note(p.sendError || (task.phase==='unknown'?'不确定这个任务有没有做完，会继续查询原任务。':''),!!p.sendError);
                if(!p.active){
                    p.ready=!!p.thread&&!!p.dir;
                    feed.refresh(true,p.target.device);
                }
                layoutPage();
                if(p.active)return p.panel&&task.phase==='running'?1100:3000;
                if(p.thread)follow(p);
            }catch(error){
                if(!valid())return;
                if(!checking || !p.unsure)throw error;
                p.active=false;
                p.unsure=true;
                note(error.message,true);
                tools.render(p,p.live||{},false);
                controls();
            }
        },0,true);
    }
    // 任务做完后接到原生会话上。读取记录要走网络，先显示回执里的答复。
    function finish(p,task,submitted){
        p.historyRead?.abort();p.readSeq++;p.reading=false;
        p.active=p.running=false;
        p.inputTurn=p.inputTarget=null;
        for(const echo of p.echoes)echo.node.remove();
        p.echoes=[];
        p.loaded=false;
        p.outcome=null;
        const previous=draftKey(p);
        p.thread={thread_id:task.codex_session_id,workspace:p.thread?.workspace||'',title:p.thread?.title||''};
        if(previous!==draftKey(p)){
            clearDraft(previous);
            remember();
        }
        p.fork=false;
        p.git=null;
        client.clear();
        const answer=task.result?.content?.[1];
        const last=p.recent?.at(-1)?.message;
        const displayed=!p.submission && !p.waitingGuide && last?.role==='assistant' && last.text===answer?.text;
        if(!displayed && (submitted || !p.latest || p.waitingGuide) && answer?.type==='text' && answer.text && !task.result.isError){
            const end=nearEnd(), [node]=messageNodes(p,[{role:'assistant',text:answer.text}]);
            p.receipt={node,previous:submitted||p.waitingGuide?p.latest:null};
            ui('items').append(node);
            if(end)toEnd();else markEnd(true);
        }
        trail(AGENTS,address(p),true);
        p.ready=false;
        layoutPage();
        read(p,{force:true});
        follow(p);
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
    function codexArgs(p,text){
        const args={workspace:p.dir,task:text,...codexPermissions(nativePerm(p.perm||'auto',false)),skip_git_repo_check:bareAccepted.has(bareKey(p))};
        if(p.target.caps.includes('agent.codex.prediction.v1'))args.prompt_suggestions=true;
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
        const effort=effortNow(p);
        if(effort)args.reasoning_effort=effort;
        return args;
    }
    function claudeSettings(p){
        const settings={}, restart=p.resuming || p.fork;
        if(!p.enhanced)return settings;
        // CLI 重新启动时只带回模型，强度和权限要一并写明。
        if(p.model)settings.model=p.model;
        if((p.effort || p.model || restart) && !p.effortFixed)settings.effort=effortNow(p)||null;
        if(p.perm || (restart && permNow(p)))settings.mode=nativePerm(permNow(p),true);
        return settings;
    }
    function acceptClaude(p,ref,settings,outgoing,text,delivery){
        saveChoice(p);
        const fresh=!p.thread || p.fork;
        const echo=outgoing.accept(delivery==='steer'?'引导已提交':p.active?'已排队':'已提交');
        echo.id=ref.inputId;
        if(fresh)p.echoes=[];
        p.echoes.push(echo);
        p.project={id:ref.id,workspace:p.dir};
        // 执行端已经记下，之后的消息不用再带。模型列表还没读到时先留着，免得名字变回别名。
        const used=p.models.length?modelNow(p):null, level=effortNow(p);
        if(used)Object.assign(p,{currentModel:used.resolved||used.slug,model:'',modelName:''});
        if('effort' in settings)Object.assign(p,{currentEffort:level,effort:''});
        if(settings.mode)Object.assign(p,{mode:settings.mode,perm:''});
        p.resuming=false;
        p.thread={thread_id:ref.session,title:p.fork?'':p.title,workspace:p.dir,managed:true};
        remember();
        if(fresh){
            p.title=(text||'附件').slice(0,80);
            p.tail=null;
            if(p.fork)ui('items').replaceChildren(echo.node);
            tools.reset(p);
        }
        if(p.tail)delete p.tail.revision; // First read after a write must not long-poll.
        p.fork=false;
        p.ready=true;
        tools.files(p);
        layoutPage();
        if(fresh)trail(AGENTS,address(p),true);
        if(fresh)scheduleModels(p);
        follow(p,true);
        feed.updateClaude(p);
    }
    async function checkCodexInput(p){
        const ref=p.unconfirmed;
        if(!current(p) || !ref?.query || p.sending)return;
        const result=await client.manage(p,'codex-task-input-status',ref.query).catch(()=>null);
        if(!current(p) || ref!==p.unconfirmed)return;
        if(result?.request_id!==ref.receipt.id || !['queued','steered','rejected'].includes(result.state))
            return note('仍未取得确认，请核对原会话，勿重复发送。',true);
        clearAgentReceipt(ref.receipt);
        p.unconfirmed=null;
        p.sendError=result.state==='rejected'?result.error:'';
        if(!p.sendError && ownsDraft(ref.attempt,ui('prompt').value,p.files)){
            ui('prompt').value='';
            p.files=[];
            tools.files(p);
            remember();
        }
        note(p.sendError || 'Codex 已接收这条消息。',!!p.sendError);
        controls();
    }
    async function submitCodexInput(p,intent,receipt,query){
        let reply, failure;
        try{
            reply=await client.manage(p,'codex-task-input',{...intent,request_id:receipt.id});
        }catch(error){failure=error.message;}
        if(!reply || reply.state==='unknown'){
            // A dropped write reply is never a reason to issue another RPC.
            reply=await client.manage(p,'codex-task-input-status',query).catch(()=>null);
        }
        const expected=intent.mode==='queue'?'queued':'steered';
        if(reply?.request_id!==receipt.id || ![expected,'rejected'].includes(reply.state))
            throw Error((failure||'未收到 Codex 的确认。')+'请核对原会话，勿重复发送。');
        clearAgentReceipt(receipt);
        return reply;
    }
    function rememberGuide(p,turn,request){
        const seen=p.recent?.filter(r=>r.key?.startsWith(turn+'/') && r.message.role==='user').length||0;
        const prior=p.waitingGuide?.turn===turn?p.waitingGuide.count:0;
        p.waitingGuide=p.lastGuide={request,turn,count:Math.max(1,seen,prior)+1,
            text:p.progress?.partial,itemId:p.progress?.partial_id};
        p.needHistory=true;
    }
    async function answerPrompt(p,request,answers){
        const target=request.target;
        const intent={...target,mode:'answer',question_id:request.id,answers};
        const receipt=await agentReceipt(p.owner,intent);
        const live=codexInput(p);
        if(!current(p) || p.pending || p.offline || p.syncError || live?.id!==target.id ||
           live.thread_id!==target.thread_id || live.turn_id!==target.turn_id ||
           !p.progress.pending.some(q=>q.async && q.id===request.id))
            throw Error('提问状态已变化，请核对当前任务。');
        const query={id:target.id,thread_id:target.thread_id,request_id:receipt.id};
        const result=await submitCodexInput(p,intent,receipt,query);
        if(result.state==='rejected')throw Error(result.error||'Codex 未接受回答。');
        if(!current(p) || p.task!==target.id || p.inputTurn!==target.turn_id ||
           p.recent?.some(row=>row.message.input_id===receipt.id))return;
        // Preserve the visible reply while history catches up. The composer and
        // its attachments belong to a separate draft.
        const items=ui('items'), previous=p.partial && ui('partial').firstElementChild;
        if(previous){
            previous.dataset.codexBefore='';
            items.append(previous);
            p.stream=null;
            p.partial='';
        }
        rememberGuide(p,target.turn_id,receipt.id);
        const text=request.questions.map((q,i)=>q.question+'\n'+answers[i].trim()).join('\n\n');
        const [node]=messageNodes(p,[{role:'user',text}]);
        node.dataset.codexInput=receipt.id;
        node.append(make('div','said-status',badge('回答已提交','good')));
        items.append(node);
        client.clear();
    }
    async function sendCodexInput(p,target,text,mode,outgoing,valid){
        const inline_images=await tools.encode(p);
        const intent={...target,mode,message:text,inline_images};
        const receipt=await agentReceipt(p.owner,intent);
        if(!valid())return;
        const query={id:target.id,thread_id:target.thread_id,request_id:receipt.id};
        p.unconfirmed={query,receipt,attempt:p.sending};
        outgoing.progress(mode==='steer'?'正在发送引导':'正在排队');
        const reply=await submitCodexInput(p,intent,receipt,query);
        p.unconfirmed=null;
        if(reply.state==='rejected')throw Error(reply.error||'Codex 未接受这条消息。');
        if(!current(p))return outgoing.acceptAway();
        const queued=reply.state==='queued';
        if(!queued)rememberGuide(p,target.turn_id,receipt.id);
        const echo=outgoing.accept(queued?'已排队':'引导已提交');
        echo.node.dataset.codexInput=receipt.id;
        if(queued){
            echo.id=receipt.id;
            p.echoes.push(echo);
            p.queued=(p.queued||0)+1;
        }
        remember();
        tools.files(p);
        layoutPage();
    }
    async function submit(delivery='queue'){
        const p=page, input=ui('prompt'), draft=input.value;
        if(!p || p.sending || ui('send').disabled || (!draft.trim() && !p.files.length))return;
        const target=codexInput(p);
        if(!target && !p.thread && p.projectId && !p.binding)return;
        if(delivery==='steer' && (!p.active || p.pending || (!p.cc && !target)))return;
        if(p.unconfirmed && !await WeviarUI.confirm({title:'再次发送',description:'上一条消息不确定有没有送到。仍要再次发送吗？',
            impact:p.cc?'同样的要求可能被执行两次。可以先在协作台核对会话 '+p.unconfirmed.session+'。':'同样的要求可能被执行两次。可以先点「核对结果」。',confirmLabel:'再次发送'}))return;
        if(!current(p) || p.sending || p.invalidated || input.value!==draft)return;
        if(target && (target.id!==codexInput(p)?.id || target.thread_id!==p.inputTarget?.thread_id ||
            target.turn_id!==p.inputTarget?.turn_id || (delivery==='steer' && p.pending)))
            return note('当前轮次已变化，请核对后再发送。',true);
        if(!p.cc)p.unconfirmed=null;
        p.readSeq++;
        p.historyRead?.abort();
        p.pollingHistory=null;
        p.reading=false;
        stopFollowing();
        const text=p.cc||draft.trim()?draft:'请查看所附图片。';
        const valid=()=>current(p) && !p.invalidated, outgoing=beginSend(p,text,!!target && delivery==='steer');
        let submitted=false;
        try{
            if(target)return await sendCodexInput(p,target,text,delivery,outgoing,valid);
            const args=p.cc?claudeSettings(p):codexArgs(p,text);
            const files=p.cc||p.files.length?await tools.encode(p):[];
            if(!valid())return;
            if(p.cc){
                const ref=await client.sendClaude(p,p.dir,text,valid,args,files,delivery,outgoing.progress);
                if(!ref)return;
                if(!current(p))return outgoing.acceptAway();
                return acceptClaude(p,ref,args,outgoing,text,delivery);
            }
            if(files.length)args.inline_images=files;
            const receipt=await agentReceipt([p.owner,p.thread?.thread_id],args);
            if(!valid())return;
            outgoing.progress('正在提交任务');
            p.task='codex_'+receipt.id;
            submitted=true;
            const {task,record}=await client.invoke(p,'submit',{...args,request_id:receipt.id});
            if(task?.id!==p.task || record?.id!==p.task || (p.account && task.owner_account!==p.account) ||
                (!p.target.local && task.owner_device!==p.target.device))throw Error('收到的任务编号或运行账户对不上。');
            if(!record.submission_warning)clearAgentReceipt(receipt);
            saveChoice(p);
            feed.started.set(p.task,text.slice(0,50));
            nodeManagement.clearTasks();
            if(!current(p)){
                if(!record.submission_warning)outgoing.acceptAway();
                return;
            }
            p.progress=p.lastGuide=p.waitingGuide=null;
            p.needHistory=true;
            p.submission=outgoing.accept(record.submission_warning?'待核对':record.phase==='queued'?'已排队':'已提交');
            remember();
            p.unsure=false;
            p.title||=text.slice(0,50);
            p.ready=false;
            p.inputTurn=p.inputTarget=null;
            p.fork=false;
            tools.reset(p);
            layoutPage();
            if(!p.thread)trail(AGENTS,address(p),true);
            if(record.submission_warning)note(record.submission_warning);
            followTask(p,p.task,record);
        }catch(error){
            if(!current(p))return;
            if(target){
                p.sendError=error.message;
                note(p.sendError,true);
            }else if(p.cc){
                p.sendError=error.message+(p.unconfirmed?' 发送结果待核对，请先查看原会话。':'');
                note(p.sendError,true);
            }else if(/Git/.test(error.message) && !p.binding){p.git={git:false};p.task=null;note('');}
            else{p.unsure=submitted;note(error.message,true);tools.render(p,p.live||{},false);}
        }finally{
            const resume=current(p) && p.thread && (p.cc?p.sending:!p.watch && !p.unsure);
            outgoing.rollback();
            if(current(p) && p.invalidated)reopen();
            else if(current(p) && target)followTask(p,target.id);
            else if(resume)follow(p);
        }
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
        answerPrompt,
        refresh(p){if(!current(p))return;if(p.cc)follow(p);else if(p.task)followTask(p,p.task);},
        acceptBare(p){bareAccepted.add(bareKey(p));controls();},start,submitting:()=>!!page?.sending});

    /* 操作 */
    ui('compose').addEventListener('submit',event=>{event.preventDefault();submit(page?.cc&&page.active?'queue':undefined);});
    ui('steer').addEventListener('click',()=>submit('steer'));
    ui('bare-ok').addEventListener('click',()=>{bareAccepted.add(bareKey(page));controls();ui('prompt').focus();});
    ui('prompt').addEventListener('input',()=>{if(page){if(!page.sending)delete drafts.get(draftKey(page))?.attempt;page.recall=0;drawSend(page);}});
    ui('suggestion').addEventListener('click',()=>useSuggestion());
    for(const name of ['compositionstart','compositionend'])ui('prompt').addEventListener(name,()=>{
        if(page){page.composing=name==='compositionstart';drawSuggestion(page);}
    });
    ui('prompt').addEventListener('blur',remember);
    ui('prompt').addEventListener('keydown',event=>{
        if(page?.sending || event.isComposing || event.keyCode===229)return;
        if(!event.shiftKey && !event.altKey && !event.ctrlKey && !event.metaKey &&
           (event.key==='Tab' || event.key==='Escape') && useSuggestion(event.key==='Escape')){
            event.preventDefault();
            event.stopPropagation();
            return;
        }
        if((event.ctrlKey||event.metaKey) && ['ArrowUp','ArrowDown'].includes(event.key)){
            const said=[...ui('items').querySelectorAll('.said[data-me]>.said-text')].reverse(), p=page;
            if(!said.length)return;
            event.preventDefault();
            if(!p.recall)p.unsent=event.target.value;
            p.recall=Math.max(0,Math.min(said.length,(p.recall||0)+(event.key==='ArrowUp'?1:-1)));
            event.target.value=p.recall?said[p.recall-1].textContent:p.unsent;
            drawSend(p);
            return;
        }
        const {value,selectionStart}=event.target;
        if((event.key==='/'&&!value || event.key==='@'&&(!selectionStart||/\s/.test(value[selectionStart-1]))) && !event.ctrlKey && !event.metaKey && !event.altKey){
            if(event.key==='/' || tools.can.mention(page)){event.preventDefault();tools.show(event.key==='/'?'commands':'files');}
        }
        if(WeviarUI.sends(event)){event.preventDefault();submit();}
    });
    ui('older').addEventListener('click',()=>read(page,{older:true}));
    ui('log').addEventListener('scroll',markEnd);
    // 发送框随草稿增高、打开工作区时，只有原来在底部的会话才跟随。
    new ResizeObserver(()=>{
        if(!shown || !page || ui('talk').hidden)return;
        if(page.atEnd)toEnd();else markEnd();
    }).observe(ui('log'));
    ui('latest').addEventListener('click',toEnd);
    ui('retry-history').addEventListener('click',()=>{
        const p=page;
        if(!p?.thread || p.reading || p.sending || p.offline)return;
        const older=!!p.failedOlder&&!!p.before;
        p.historyPermanent=false;
        read(p,{older,force:true});
        if(!p.watch)follow(p);
    });
    ui('reload').addEventListener('click',()=>{
        const p=page;
        if(p.task && (p.active || p.unsure || !p.thread)){
            if(p.thread)read(p,{force:true});
            followTask(p,p.task);
        }
        else if(p.cc && p.enhanced && p.thread?.managed && p.tail?.source && p.loaded && !p.syncError){
            delete p.tail.revision;
            follow(p);
        }
        else if(p.thread){
            stopFollowing();
            read(p,{force:true});
            follow(p);
        }
    });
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
            setText('agents-opening-note','正在打开这个会话…');
            ui('retry-open').hidden=true;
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
        else {
            const source=feed.source(device,kind);
            const why=!source||source.offline?'设备离线或尚未提供 Claude Code。':
                source.error?'目录读取失败。'+source.error:source.loading||source.refreshing||!source.at?'':'已读完目录，仍未找到这个会话。';
            setText('agents-opening-note',why||'正在打开这个会话…');
            ui('retry-open').hidden=!why;
        }
    }
    ui('retry-open').addEventListener('click',()=>{
        if(!wanted)return;
        feed.refresh(true,wanted[0],wanted[1]);resolveVisit();
    });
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
            feed.refresh(false,null,null,view.devices);
            feed.loadGroups();
            if(p && leftAt){
                if(!p.cc && !p.active && !p.running && away<1000)p.watch?.resume();
                else p.watch?.wake();
            }
        }else feed.refresh(false,null,null,view.devices,true);
        if(page && (page.invalidated && !page.offline || page.target.connection!==agentTarget(page.target.device).connection ||
            replaced(page,agentTarget(page.target.device))))reopen();
        else if(page?.offline && !deviceState(page.target.device).offline)reopen();
        drawList();
        layoutPage();
    }
    function catchUp(){
        if(shown && !document.hidden)page?.watch?.wake();
    }
    document.addEventListener('visibilitychange',catchUp);
    window.addEventListener('online',catchUp);
    window.addEventListener('pageshow',catchUp);
    document.addEventListener('wevia-connections-invalidated',event=>{
        for(const key of reading.keys())if(event.detail.has(JSON.parse(key)[0][0]))reading.delete(key);
        // 旧连接上的读取和跟随全部作废。页面随后用新连接重新打开。
        if(page && event.detail.has(page.target.device)){
            stopFollowing();
            page.historyRead?.abort();
            page.invalidated=true;
            page.readSeq++;
            page.reading=false;
        }
    });
    setInterval(()=>{
        if(!shown || document.hidden)return;
        if(Date.now()-listAt>60000){listAt=Date.now();feed.refresh(false,null,null,view.devices);}
        else feed.refreshActive();
    },15000);

    return {show,suspend,visit,start,open,
        compose:device=>start({device}),
        // 项目页带着目录和绑定来新建，或打开一个已有的项目会话。
        openProject(target,provider,binding,session){
            const device=target.id, path=binding.project.working_directory;
            if(!session)return start({device,path,binding,provider,project_id:binding.project.project_id,directory_id:binding.project.directory_id});
            const id=provider==='claude'?session.id:session.native_session_id;
            const found=feed.find([device,provider,id].join('/'));
            open(found?{...found,binding}:{device,provider,id,title:session.label,workspace:path,managed:true,binding,project:provider==='claude'?{id:session.native_project_id,workspace:path}:null});
        },
        // 首页用：正在做的、等你确认的，以及最近的几个会话。
        overview(){
            const lively=[], recent=[], since=Date.now()-86400000;
            for(const row of feed.rows()){
                const state=sessionState(row), active=['warn','busy'].includes(state?.[1]);
                if(!active && (recent.length===3 || !(row.time>since)))continue;
                (active?lively:recent).push({key:row.key,device:row.device,label:row.label,title:row.title,time:row.time,
                    state,task:row.task?.id,href:sessionHref(row)});
            }
            return lively.concat(recent);
        },
        refreshActive:feed.refreshActive};
}

'use strict';
const $ = id => document.getElementById(id);
const node = (tag,cls='',text='') => { const e=document.createElement(tag); e.className=cls; e.textContent=text; return e; };
const device=document.body.dataset.executionDevice||'执行设备';
const time=value=>value?new Date(value).toLocaleString('zh-CN'):'';
const current={usage_ledger:{}};
const url=new URL(location.href);
let project=url.searchParams.get('project')||'', opened=null, selection=0, listing=0, browsing=0;
let connecting=false, settingsTarget=null;
let folder=null, revision=null, inputQueue=null, projects=[];
let screenTimer, nextScreenAt=Infinity, readingScreen=false, screenRequested=false, inputUntil=0;
let historyRows=[], activeRows=[];
let activeStamp;
const term=new Terminal({cursorBlink:true,scrollback:4000,allowProposedApi:false,fontSize:14,
    fontFamily:'Consolas, "SFMono-Regular", monospace',theme:{background:'#171b21',foreground:'#e2e8f0'}});
term.open($('terminal'));
function toast(text){$('error').textContent=text;$('error').hidden=!text}
async function request(path,body){
    const options=body===undefined?{}:{method:'POST',headers:{'Content-Type':'application/json',
        'X-Workspace-Token':document.querySelector('meta[name=workspace-token]').content},body:JSON.stringify(body)};
    if(path==='/api/cc-terminal'){
        options.priority='high';
        // A delayed snapshot is disposable. Never time out and replay a write.
        if(body?.action==='screen'&&body.revision!=null&&typeof AbortSignal.timeout==='function')
            options.signal=AbortSignal.timeout(2200);
    }
    const response=await fetch(path,options), value=await response.json();
    const route=response.headers?.get?.('x-weviar-route');
    if(path==='/api/cc-terminal'){
        const name=keyStream?.ready?'实时连接':({mesh:'织域',proxy:'本机代理',direct:'SSH 直连'})[route];
        if(name){
            const tag=$('route-label')||node('small','',name);
            if(!tag.id){tag.id='route-label';$('translation').before(tag)}
            if(tag.textContent!==name)tag.textContent=name;
        }else $('route-label')?.remove();
    }
    if(!response.ok)throw Error(value.error||'请求失败');
    return value;
}
function run(fn){return (...args)=>Promise.resolve().then(()=>fn(...args)).catch(e=>toast(e.message))}
function button(text,fn,cls=''){const b=node('button',cls,text);b.type='button';b.onclick=run(fn);return b}
function icon(name){
    const svg=document.createElementNS('http://www.w3.org/2000/svg','svg');
    const use=document.createElementNS(svg.namespaceURI,'use');
    svg.setAttribute('class','icon');svg.setAttribute('aria-hidden','true');
    use.setAttribute('href','#i-'+name);svg.append(use);return svg;
}
async function copyValue(b,value){
    if(!value)return;
    try{await navigator.clipboard.writeText(value)}
    catch{toast('剪贴板不可用，请选中文字复制');return}
    b.replaceChildren(icon('check'));b.classList.add('copied');
    clearTimeout(b.feedback);
    b.feedback=setTimeout(()=>{b.replaceChildren(icon('copy'));b.classList.remove('copied')},1500);
}
$('copy-session').onclick=()=>copyValue($('copy-session'),chat?.session);
function query(path,params){return path+'?'+new URLSearchParams(params)}
function terminalApi(target,action,extra={}){return request('/api/cc-terminal',{...target,action,...extra})}
function resetView(){
    closeKeyStream();
    connecting=false;
    settingsTarget=null;
    $('quota-settings').close();
    closeChat();
    selection++;opened=null;revision=null;term.reset();$('empty').hidden=false;$('title').textContent='选择会话';
    $('wait-row').hidden=true;
    $('translation').textContent='';setStatus('');$('detail-session').textContent='';setControls();
}
function setStatus(text,working=false){
    $('terminal-status').textContent=text;
    $('terminal-status').dataset.working=String(working);
    $('detail-status').textContent=text||'选择会话';
    $('detail-status').dataset.working=String(working);
}
function setControls(){
    for(const b of [...document.querySelectorAll('[data-command],[data-key]'),$('mention'),$('attach'),$('session-files'),$('stop'),$('show-terminal')])b.disabled=!opened||connecting;
    $('new-session').disabled=$('settings-open').disabled=$('session-browser').disabled=!project;
    $('copy-session').disabled=!chat?.session;
    $('draft-export').disabled=$('draft-import').disabled=!project||connecting;
    $('empty-title').textContent=!project?'选择项目文件夹':chat?'开始对话':'想在这个项目里做些什么？';
    $('empty-note').textContent=!project?'在侧栏添加执行设备上的文件夹':chat?'输入消息开始，或按 / 查看命令':'直接发送消息新建会话，或从侧栏接回已有会话';
    updateComposer();
}
function saveLocation(sid){
    const next=new URL(location.href);
    if(project)next.searchParams.set('project',project);
    if(sid)next.searchParams.set('session',sid);else next.searchParams.delete('session');
    history.replaceState(null,'',next);
}
function showProject(id){
    if(project!==id){
        listing++;
        historyRows=[];
        renderHistory('');
    }
    project=id;const p=projects.find(x=>x.id===id);
    $('project-name').textContent=p?.name||'Claude Code';
    $('project-path').textContent=p?.workspace||'';$('projects').value=id;setControls();
    $('project-path').title=p?.workspace||'';
    $('desktop-environment-path').textContent=p?.workspace||'';
}
async function selectProject(id,save=true,skipHistory=false){
    resetView();showProject(id);restoreDraft();
    if(save)saveLocation(null);
    if(!skipHistory)await listHistory();
}
async function refreshProjects(){
    const data=await request('/api/projects');projects=data.projects;
    $('projects').replaceChildren(...projects.map(p=>{
        const option=new Option(p.name,p.id);option.title=p.workspace;return option;
    }));
    $('projects').value=project;
    renderQuota(data.quota);
    return data.selected;
}
async function loadProjects(preferred=project,save=true,opening=false){
    const selected=await refreshProjects();
    const chosen=projects.find(p=>p.id===preferred)?.id||selected||projects[0]?.id||'';
    await selectProject(chosen,save,opening&&chosen===preferred);
}
async function followSession(id,sid,title,seq){
    if(!projects.some(p=>p.id===id))await refreshProjects();
    if(seq!==selection)return;
    if(project!==id){settingsTarget=null;$('quota-settings').close()}
    closeChat();showProject(id);openChat(id,sid,title);
    showSessionId(sid);
    saveLocation(sid);
}
async function listHistory(force=true){
    const seq=++listing,id=project;
    if(!id){historyRows=[];renderHistory('');return}
    const data=await request(query('/api/sessions',{id,refresh:force?'1':'0'}));
    if(seq!==listing||id!==project)return;
    historyRows=data.sessions;
    renderHistory(data.warning||(!historyRows.length?'暂无会话':''));
    const selected=historyRows.find(row=>row.session_id===chat?.session);
    if(selected?.title)$('title').textContent=selected.title;
}
function sessionButton(row,detail=false,running=false){
    const id=row.project||project;
    const label=row.title&&row.title!==row.session_id?row.title:'未命名会话 · '+row.session_id.slice(0,6);
    const selected=id===project && row.session_id===chat?.session;
    const b=button('',async()=>{
        closeSidebar();
        if($('sessions-dialog').open)$('sessions-dialog').close();
        if(id!==project&&!running){
            await selectProject(id);
            if(project!==id)return;
        }
        if(!opened||keyStream?.uncertain||opened.session!==row.session_id||opened.id!==id||running&&row.terminal!==opened.terminal)
            await openSession(row.session_id,false,label,running?row:null);
    },'sidebar-session'+(selected?' active':''));
    b.title=[label,row.cwd,row.session_id].filter(Boolean).join('\n');
    b.setAttribute('aria-current',String(selected));
    const caption=node('span','session-caption');
    caption.append(node('span','session-label',label));
    if(running){
        const name=projects.find(p=>p.id===id)?.name||row.cwd||id;
        const status=({busy:'处理中',idle:'空闲',waiting:'等待操作'})[row.status]||'运行中';
        const version=row.cli_version?'CLI '+row.cli_version+(row.cli_target?' → '+row.cli_target+' 待切换':''):'';
        caption.append(node('small','',name+' · '+status+' · '+row.session_id.slice(0,6)));
        if(version){
            caption.append(node('small','',version));
            b.title+='\n'+version;
        }
        b.dataset.status=row.status||'running';
    }else if(detail)caption.append(node('small','',row.cwd||row.session_id));
    b.append(node('i','session-dot'+(running||row.alive?' running':'')),caption);
    return b;
}
function renderHistory(message=$('history-status').textContent){
    const status=$('history-status');
    status.textContent=message;status.hidden=!message;
    const live=new Set(activeRows.filter(r=>r.project===project).map(r=>r.session_id));
    const rows=historyRows.filter(r=>!live.has(r.session_id));
    $('history').replaceChildren(...rows.map(row=>sessionButton(row)));
    renderSessionSearch();
}
function renderSessionSearch(){
    const term=$('session-search').value.trim().toLocaleLowerCase();
    const rows=historyRows.filter(row=>[row.title,row.session_id,row.cwd].some(value=>value?.toLocaleLowerCase().includes(term)));
    $('session-search-results').replaceChildren(...(rows.length?rows.map(row=>sessionButton(row,true)):[node('p','sidebar-note','没有匹配的会话')]));
}
async function refreshRunning(){
    const data=await request('/api/cc-running');
    renderRunning(data.sessions||[]);
}
function renderRunning(rows=activeRows){
    activeRows=rows;
    const stamp=JSON.stringify([project,chat?.session,rows]);
    if(stamp===activeStamp)return;
    activeStamp=stamp;
    $('running-heading').hidden=!rows.length;
    $('running-count').textContent=rows.length;
    $('running-sessions').replaceChildren(...rows.map(row=>sessionButton(row,true,true)));
    renderHistory();
}
function showSessionId(sid){
    $('detail-session').textContent='会话 ID · '+sid.slice(0,8);
    $('detail-session').title=sid;
    $('copy-session').disabled=false;
}
function eventLabel(entry){
    if(entry.task)return ['后台任务',{complete:'已完成',error:'失败',cancelled:'已取消',timed_out:'超时'}[entry.phase]||'状态未知',entry.command].filter(Boolean).join(' · ');
    const number=entry.pr?.number||entry.issue?.number;
    const kind=({issues:'Issue',issue_comment:'评论',pull_request:'PR',pull_request_review:'审查',
        pull_request_review_comment:'代码评论',push:'推送'})[entry.event]||entry.event;
    const action=({opened:'新建',closed:'关闭',created:'新增',reopened:'重新打开',synchronize:'更新',submitted:'提交'})[entry.action];
    return [entry.repo,kind+(number?' #'+number:''),action||entry.action].filter(Boolean).join(' · ');
}
let noticeRequest=0,noticeStamp='';
function clearNotifications(){
    noticeRequest++;noticeStamp='';
    $('review-row').hidden=$('github-activity').hidden=true;
    $('notification-dialog').close();
    $('review-results').textContent='';
    $('review-list').replaceChildren();
}
function reviewItem(target,entry){
    const box=node('section','review-item');
    box.append(node('strong','',eventLabel(entry)+(entry.merged?' 等 '+(entry.merged+1)+' 条':'')),node('time','',time(entry.received_at)));
    if(entry.purpose)box.append(node('p','',entry.purpose));
    if(entry.reason)box.append(node('p','',entry.reason));
    box.append(node('code','','事件 ID · '+entry.delivery_id));
    const controls=node('div','review-controls');
    const act=async decision=>{
        if(target!==opened||!box.isConnected)return;
        if(decision==='retry'&&!confirm('补发这条通知可能让 Claude 重复处理同一事件。确认已核对会话并补发一次？'))return;
        if(decision==='skip'&&!confirm('跳过这条通知并保留事件记录？其他通知和监听不会受影响。'))return;
        for(const b of controls.children)b.disabled=true;
        const feedback=$('review-results');
        try{
            const result=await terminalApi(target,'review-notification',{decision,sequence:entry.sequence,attempt:entry.attempt});
            if(target!==opened)return;
            feedback.textContent=({sent:'已在原会话中找到这条通知，无需补发。',skipped:'已跳过这条通知，记录已保留。',
                review:'原生记录里暂时没有这条通知。',unconfirmed:'已尝试补发一次，正在等待会话确认。'})[result.status];
        }catch(e){
            if(target===opened)feedback.textContent=e.message+'。请核对当前状态，避免重复操作。';
        }finally{
            if(target===opened)await refreshNotifications();
            for(const b of controls.children)b.disabled=false;
        }
    };
    controls.append(button('重新核对',()=>act('check'),'button small'),button('跳过',()=>act('skip'),'button small'),
        button('补发一次',()=>act('retry'),'button primary small'));
    box.append(controls);return box;
}
async function refreshNotifications(){
    const target=opened;
    if(!target||document.hidden)return;
    const seq=++noticeRequest;
    try{
        const state=await request(query('/api/cc-notifications',{id:target.id,session:target.session}));
        if(target!==opened||seq!==noticeRequest||!Array.isArray(state.reviews))return;
        $('github-activity').hidden=!state.listening&&!state.pending&&!state.count&&!state.expired_at;
        $('github-summary').textContent=[state.listening+' 条生效',state.pending?state.pending+' 条投递中':'',
            state.expired_at&&!state.listening?'已到期 · '+time(state.expired_at):'',
            state.count?state.count+' 条待核对':''].filter(Boolean).join(' · ');
        $('review-row').hidden=!state.count;
        $('review-label').textContent=state.count+' 条 GitHub 通知待核对，后续事件继续投递';
        const stamp=JSON.stringify(state.reviews);
        if(noticeStamp===stamp)return;
        noticeStamp=stamp;
        const rows=state.reviews.map(entry=>reviewItem(target,entry));
        if(state.count>rows.length)rows.push(node('p','','当前显示最早的 '+rows.length+' 条，处理后继续显示其余通知。'));
        if(!rows.length)rows.push(node('p','','当前会话没有待核对的通知。'));
        $('review-list').replaceChildren(...rows);
    }catch(e){
        if(target!==opened||seq!==noticeRequest)return;
        $('github-activity').hidden=false;
        $('github-summary').textContent='暂时无法查询';
        if($('notification-dialog').open)$('review-results').textContent='读取通知失败，正在重试。';
    }
}
$('review-open').onclick=()=>{$('review-results').textContent='';$('notification-dialog').showModal();refreshNotifications()};
document.addEventListener('visibilitychange',refreshNotifications);
setInterval(refreshNotifications,10000);
function size(){
    const box=$('terminal'),screen=box.querySelector('.xterm-screen'),bounds=screen?.getBoundingClientRect();
    if(!bounds?.width||!bounds.height)return {cols:100,rows:30};
    return {cols:Math.max(12,Math.min(500,Math.floor(box.clientWidth/(bounds.width/term.cols)))),
        rows:Math.max(4,Math.min(300,Math.floor(box.clientHeight/(bounds.height/term.rows))))};
}
async function requestTerminalOpen(args,current){
    let reviewed_inputs=[];
    while(current()){
        const data=await request('/api/cc-open',{...args,reviewed_inputs});
        if(!current())return;
        if(data.more_inputs){reviewed_inputs=[];continue}
        if(!data.input_review)return data;
        const preview=data.input_review.map(row=>'• '+(row.preview||'消息 '+row.id.slice(0,8))+
            (row.attachments?'（附件 '+row.attachments+' 个）':'')).join('\n');
        if(!confirm('上次受管会话已退出，以下消息是否送达仍未确认。\n\n'+preview+
            '\n\n请核对原会话记录。确认后保留这些消息的原记录并继续打开终端，不会重新发送。'))
            throw Error('已保留待核对的消息，尚未打开终端');
        reviewed_inputs=data.input_review.map(row=>row.id);
    }
}
async function openSession(sid,fresh,title,running=null){
    const id=running?.project||project;
    if(!id)return;
    resetView();toast('');const seq=selection;
    connecting=true;
    if(id!==project)showProject(id);
    openChat(id,sid,title);chat.newSession=fresh;setControls();
    setStatus('正在连接 Claude…');
    let data;
    try{
        data=await requestTerminalOpen({id,session:sid,new:fresh,terminal:running?.terminal,...size()},()=>seq===selection);
        if(seq!==selection)return;
        if(data.project&&data.project!==id||data.session!==sid)await followSession(data.project||id,data.session,title,seq);
    }
    catch(e){
        if(seq===selection){connecting=false;if(chat)chat.disconnected=true;setStatus('接回失败');toast(e.message);setControls()}
        if(seq===selection&&!historyRows.length)run(()=>listHistory(false))();
        return;
    }
    if(seq!==selection)return;
    connecting=false;
    opened={id:project,session:data.session,terminal:data.terminal};revision=null;
    openKeyStream(opened);
    setStatus('正在就绪…');setControls();saveLocation(data.session);closeSidebar();
    showSessionId(data.session);
    refreshNotifications();
    refreshScreen();await resize();
    if(seq===selection){
        $('message-input').focus();
        run(()=>listHistory(false))();
        run(refreshRunning)();
    }
}
async function resize(){
    const target=opened;if(!target)return;
    const {cols,rows}=size();if(cols!==term.cols||rows!==term.rows){
        term.resize(cols,rows);await terminalApi(target,'resize',{cols,rows});
    }
}
new ResizeObserver(run(resize)).observe($('terminal'));
// An optional same-origin, account-bound stream. The regular terminal
// remains usable on nodes without it. Only remote PTY frames are rendered.
let keyStream;
function closeKeyStream(){
    const stream=keyStream;
    keyStream=null;
    stream?.socket.close();
}
function openKeyStream(target,retry=0){
    if(!document.body.dataset.ccStream||typeof WebSocket==='undefined')return;
    let socket;
    try{socket=new WebSocket(new URL('/api/cc-stream',location.href.replace(/^http/,'ws')))}
    catch{return}
    const stream=keyStream={target,socket,seq:0,ack:0,ready:false};
    socket.onopen=()=>socket.send(JSON.stringify({id:target.id,session:target.session,terminal:target.terminal,
        csrf:document.querySelector('meta[name=workspace-token]').content}));
    socket.onmessage=event=>{
        if(opened!==target||keyStream!==stream){socket.close();return}
        const value=JSON.parse(event.data);
        if(value.ready){stream.ready=true;refreshScreen()}
        if(value.frame)paintFrame(target,value.frame);
        if(value.ack){
            if(value.ack!==stream.ack+1){socket.close();return}
            stream.ack=value.ack;
            if(stream.ack===stream.seq){
                stream.done?.();
                stream.done=null;
                stream.sending=null;
            }
            clearTimeout(stream.timer);
            if(stream.done)stream.timer=setTimeout(()=>socket.close(),12000);
        }
    };
    socket.onclose=()=>{
        clearTimeout(stream.timer);
        const wasReady=stream.ready;
        stream.ready=false;
        stream.done?.();stream.done=null;stream.sending=null;
        if(opened!==target||keyStream!==stream)return;
        if(stream.ack<stream.seq){
            stream.uncertain=true;
            toast('输入交付未确认，已暂停按键。请核对终端后重新接回。');
        }else if(wasReady||retry<2){
            setTimeout(()=>{
                if(opened===target&&keyStream===stream)openKeyStream(target,wasReady?1:retry+1);
            },wasReady||!retry?800:3000);
        }
        refreshScreen();
    };
}
function streamInput(stream,data){
    stream.lastKeyAt=performance.now();
    if(data.length>2048){
        for(let start=0;start<data.length;){
            let end=Math.min(data.length,start+2048);
            if(end<data.length&&/[\uD800-\uDBFF]/.test(data[end-1]))end--;
            streamInput(stream,data.slice(start,end));start=end;
        }
        return stream.sending;
    }
    if(!stream.done){
        stream.sending=new Promise(resolve=>{stream.done=resolve});
        stream.timer=setTimeout(()=>stream.socket.close(),12000);
    }
    try{stream.socket.send(JSON.stringify({seq:++stream.seq,data}))}
    catch{stream.socket.close()}
    return stream.sending;
}
function write(data){
    const target=opened;if(!target||!data||connecting)return;
    if(keyStream?.target===target&&(keyStream.uncertain||
       (keyStream.done&&keyStream.socket.readyState!==WebSocket.OPEN)))return;
    if(keyStream?.target===target&&keyStream.ready&&keyStream.socket.readyState===WebSocket.OPEN
        && !(inputQueue?.target===target&&inputQueue!==keyStream&&inputQueue.sending)){
        inputQueue=keyStream;
        return streamInput(keyStream,data);
    }
    if(inputQueue?.target!==target||inputQueue.socket)inputQueue={target,pending:[],sending:null,lastKeyAt:-Infinity};
    const queue=inputQueue;
    const now=performance.now(),afterPause=now-queue.lastKeyAt>200;
    queue.lastKeyAt=now;
    // Batch only text with text, or identical cursor/erase keys produced by
    // key repeat. Enter, paste boundaries and shortcuts keep their own writes.
    let group=null;
    if(!/[\x00-\x1f\x7f-\x9f]/.test(data))group='text';
    else if(/^(?:[\b\x7f]|\x1b(?:\[|O)[A-D])$/.test(data))group=data;
    const last=queue.pending.at(-1);
    const limit=group==='text'?2048:16*data.length;
    if(group&&last?.group===group&&last.data.length+data.length<=limit)last.data+=data;
    else{
        let chunk='';
        for(const c of data){
            if(chunk.length+c.length>2048){queue.pending.push({data:chunk,group});chunk=''}
            chunk+=c;
        }
        queue.pending.push({data:chunk,group,afterPause});
    }
    if(!queue.sending)queue.sending=flushInput(queue);
    return queue.sending;
}
async function flushInput(queue){
    try{
        while(!connecting&&opened===queue.target&&queue.pending.length){
            let {data,group,afterPause}=queue.pending.shift();
            // One ordered terminal write for edits accumulated during the last
            // round trip. Never combine Enter, shortcuts or bracketed pastes.
            while(group && queue.pending[0]?.group && data.length+queue.pending[0].data.length<=2048)
                data+=queue.pending.shift().data;
            const quiet=performance.now()-queue.lastKeyAt>48;
            const preview=queue.pending.length===0 && (afterPause || quiet || group);
            const delivery=terminalApi(queue.target,'write',preview?{data,preview:revision}:{data});
            if(preview){
                // Give the native TUI one paint, then read while the write
                // acknowledgement travels back. Bursts prioritize queued input.
                inputUntil=performance.now()+200;
                refreshScreen(24);
            }else inputUntil=0;
            const result=await delivery;
            if(opened===queue.target){
                const painted=paintFrame(queue.target,result?.preview);
                if(!painted)refreshScreen();
            }
        }
    }catch(e){
        if(opened===queue.target)toast('输入交付未确认，请核对终端内容。'+e.message);
    }finally{
        queue.pending.length=0;queue.sending=null;
    }
}
term.onData(data=>{if(!$('native-panel').inert)write(data)});
function helpForScreen(){
    const b=term.buffer.active,lines=[];
    for(let i=Math.max(0,b.length-term.rows);i<b.length;i++)lines.push(b.getLine(i)?.translateToString(true)||'');
    const text=lines.join('\n');
    if(/trust (?:the files|this folder|this workspace)|trust this (?:folder|directory)/i.test(text))return '目录信任确认 · 核对上方项目路径，再用方向键选择，回车确认。';
    if(/allow (?:once|always)|yes, allow|do you want to (?:allow|proceed)|permission required/i.test(text))return '权限确认 · Allow once 允许本次，Always allow 始终允许，Deny 拒绝。方向键选择，回车确认。';
    if(/select (?:a )?model|choose (?:a )?model/i.test(text))return '模型选择 · 方向键选择模型，回车确认，Esc 返回。';
    if(/thinking effort|select effort|effort level/i.test(text))return '思考强度 · low 低，medium 中，high 高，xhigh 更高，max 最高。';
    if(/manage MCP servers|MCP server status/i.test(text))return 'MCP 服务 · Connected 已连接，Disconnected 已断开，Failed 连接失败。选中服务可查看工具或重新连接。';
    if(/background tasks|no .*background tasks/i.test(text))return '后台任务 · Running 运行中，Completed 已完成，Failed 失败，Stopped 已停止。';
    if(/context usage|context window usage/i.test(text))return '上下文用量 · Messages 对话，System prompt 系统指令，Tools 工具，Free space 可用空间。';
    if(/select (?:one or more|all that apply)|space to (?:select|toggle)/i.test(text))return '多项选择 · 方向键移动，空格勾选，回车提交。';
    if(/select (?:a )?(conversation|session)|resume session/i.test(text))return '原生会话历史 · 输入名称搜索，方向键选择，回车继续原会话。';
    if(/yes.*don.t ask|always allow|allow.*this session/i.test(text))return '工具授权 · Yes 同意本次，Always allow 记住允许，No 拒绝。';
    if(/plan mode|approve.*plan/i.test(text))return '计划模式 · 核对计划，再在原生选项中选择批准、修改或返回。';
    if(/enter to select|enter to confirm|esc to cancel/i.test(text))return '↑ ↓ 选择 · Enter 确认 · Esc 返回';
    if(/shift\+tab to cycle/i.test(text))return 'Shift+Tab 切换权限模式 · / 查看原生命令 · @ 引用执行设备上的文件';
    return '';
}
function scheduleScreen(delay){
    clearTimeout(screenTimer);
    nextScreenAt=performance.now()+delay;
    screenTimer=setTimeout(pollScreen,delay);
}
function refreshScreen(delay=0){
    if(document.hidden)return;
    if(readingScreen){screenRequested=true;return}
    if(performance.now()+delay<nextScreenAt)scheduleScreen(delay);
}
document.addEventListener('visibilitychange',()=>{if(opened)refreshScreen()});
function paintFrame(target,frame){
    if(!frame||target!==opened||typeof frame.screen!=='string'||!Number.isInteger(frame.revision)
            ||revision!==null&&frame.revision<=revision)return false;
    revision=frame.revision;
    if(term.cols!==frame.cols||term.rows!==frame.rows)term.resize(frame.cols,frame.rows);
    term.write(frame.screen,()=>{if(opened===target&&revision===frame.revision)observeFrame(frame)});
    return true;
}
async function pollScreen(){
    let target=opened;
    if(keyStream&&keyStream.target!==target)closeKeyStream();
    const started=performance.now();
    readingScreen=true;screenRequested=false;nextScreenAt=Infinity;
    let delay=$('native-panel').inert?480:180;
    try{
        if(keyStream?.ready&&started-keyStream.lastKeyAt<600&&started-keyStream.lastStatusAt<4000){
            delay=650;
            return;
        }
        if(target&&!document.hidden){
            if(keyStream?.ready)keyStream.lastStatusAt=started;
            const frame=await terminalApi(target,'screen',{revision});
            if(opened===target){
                if(frame.binding_lost){
                    endChat();
                    setStatus('需要重新接回');
                    $('send-state').textContent='无法确认终端归属，草稿已保留。请从运行中的会话重新接回。';
                    run(refreshRunning)();
                    return;
                }
                $('wait-row').hidden=!frame.quota_wait;
                if(frame.quota_wait)$('wait-status').textContent=frame.quota_pending?'续接已尝试，等待原生会话确认':
                    frame.quota_wait*1000>Date.now()?'等待额度恢复 · '+time(frame.quota_wait*1000)+' 复查':'正在复查额度，等待终端空闲';
                $('cancel-wait').textContent=frame.quota_pending?'停止等待确认':'取消本次续接';
                target.waitId=frame.quota_id;
                if(frame.quota_review)$('wait-status').textContent='续接未确认，请核对原生记录。后续通知可继续投递。';
                if(frame.quota_review)$('cancel-wait').textContent='知道了';
                if(frame.session&&(frame.session!==target.session||frame.project!==target.id)){
                    connecting=true;setControls();
                    await followSession(frame.project,frame.session,'继续会话',selection);
                    if(opened!==target)return;
                    opened={...target,id:project,session:frame.session};target=opened;
                    closeKeyStream();openKeyStream(target);
                    connecting=false;setControls();
                    revision=null;
                    run(listHistory)();run(refreshRunning)();refreshNotifications();
                }else if(connecting){connecting=false;setControls()}
                if(frame.ended){endChat();run(listHistory)();run(refreshRunning)()}
                else if(paintFrame(target,frame)){
                    delay=$('native-panel').inert?200:32;
                }else if(frame.revision===revision)observeFrame(frame);
            }
        }
        if(keyStream?.ready)delay=1600;
        else if(performance.now()<inputUntil)delay=Math.max(0,32-(performance.now()-started));
    }catch(e){if(target&&opened===target)setStatus(e.message)}
    finally{
        readingScreen=false;
        scheduleScreen(opened&&!document.hidden?(screenRequested?0:delay):650);
    }
}
async function browse(path){
    const seq=++browsing;folder=null;$('choose-folder').disabled=true;$('folder-status').textContent='正在读取…';
    try{
        const data=await request(path?query('/api/project-folders',{path}):'/api/project-folders');
        if(seq!==browsing)return;folder=data.path;$('folder-path').textContent=folder;
        $('roots').replaceChildren(button('主目录',()=>browse()),...data.roots.map(p=>button(p,()=>browse(p))));
        $('up').disabled=!data.parent;$('up').onclick=run(()=>browse(data.parent));
        $('children').replaceChildren(...data.folders.map(d=>button(d.name,()=>browse(d.path))));
        $('folder-status').textContent=data.folders.length?'':'当前目录没有子文件夹';$('choose-folder').disabled=false;
    }catch(e){if(seq===browsing)$('folder-status').textContent=e.message}
}
$('add-project').onclick=run(async()=>{$('folders').showModal();await browse()});
$('choose-folder').onclick=run(async()=>{if(!folder)return;$('choose-folder').disabled=true;
    try{const data=await request('/api/projects',{workspace:folder});$('folders').close();await loadProjects(data.id)}
    finally{$('choose-folder').disabled=!folder}});
$('projects').onchange=run(()=>selectProject($('projects').value));
$('refresh').onclick=run(()=>Promise.all([listHistory(),refreshRunning()]));
$('new-session').onclick=run(()=>openSession(crypto.randomUUID(),true,'新会话'));
$('session-browser').onclick=()=>{
    closeSidebar();
    $('session-search').value='';renderSessionSearch();
    $('sessions-dialog').showModal();$('session-search').focus();
};
$('session-search').oninput=renderSessionSearch;
$('stop').onclick=run(async()=>{const target=opened;if(!target||!confirm('结束当前 CLI 进程？正在执行的操作会停止，聊天记录会保留。'))return;
    const result=await terminalApi(target,'stop');if(target===opened){if(result.ended){endChat();await Promise.all([listHistory(),refreshRunning()])}
        else showNative('请在原生终端完成退出确认，或输入 /exit。')}});
function closeSidebar(){
    document.body.classList.remove('sidebar-open');
    if(innerWidth<=760)$('sidebar-toggle').setAttribute('aria-expanded','false');
}
$('sidebar-toggle').onclick=()=>{
    const open=innerWidth<=760?document.body.classList.toggle('sidebar-open'):!document.body.classList.toggle('sidebar-collapsed');
    $('sidebar-toggle').setAttribute('aria-expanded',String(open));
};
$('sidebar-backdrop').onclick=closeSidebar;
if(innerWidth<=760)$('sidebar-toggle').setAttribute('aria-expanded','false');
function showDetails(open){
    document.body.classList.toggle('rail-open',open);
    $('desktop-details').setAttribute('aria-expanded',String(open));
}
$('desktop-details').onclick=()=>showDetails(!document.body.classList.contains('rail-open'));
$('desktop-evidence-close').onclick=()=>showDetails(false);
showDetails(innerWidth>=1300);
$('actions').addEventListener('click',event=>{
    if(event.target.closest('button'))$('actions').hidePopover();
});
$('cancel-wait').onclick=run(async()=>{
    const target=opened;
    if(target?.waitId)await terminalApi(target,'cancel-wait',{failure_id:target.waitId});
    refreshScreen();
});
for(const b of document.querySelectorAll('[data-close]'))b.onclick=()=>b.closest('dialog').close();
for(const b of document.querySelectorAll('[data-command]')){
    b.title='打开原生 /'+b.dataset.command;
    b.onclick=run(()=>sendChat('/'+b.dataset.command));
}
const keySequences={up:'\x1b[A',down:'\x1b[B',tab:'\t',mode:'\x1b[Z',esc:'\x1b',enter:'\r'};
for(const b of document.querySelectorAll('[data-key]'))b.onclick=()=>{write(keySequences[b.dataset.key]);term.focus()};
function commandList(){
    const q=$('command-search').value.toLowerCase();
    $('command-list').replaceChildren(...terminalCommandHelp.filter(([name,h])=>(name+h.description).toLowerCase().includes(q))
        .map(([name,h])=>button('/'+name+'　'+h.description,()=>{$('commands').close();insertDraft('/'+name+' ')})));
}
$('commands-open').onclick=()=>{commandList();$('commands').showModal();$('command-search').focus()};$('command-search').oninput=commandList;
$('mention').onclick=()=>insertDraft('@');$('attach').onclick=()=>$('file').click();
async function upload(files){
    const target=opened;
    if(!target){if(files.length)toast('请先打开会话，再上传或粘贴文件');return}
    for(const file of files){
        if(opened!==target)return;
        const path=query('/api/cc-attachment',{id:target.id,session:target.session,terminal:target.terminal,name:file.name});
        const response=await fetch(path,{method:'POST',headers:{'Content-Type':'application/octet-stream',
            'X-Workspace-Token':document.querySelector('meta[name=workspace-token]').content},body:file});
        const saved=await response.json();
        if(!response.ok)throw Error(saved.error||'上传失败');
        if(opened!==target)return;insertDraft('@'+JSON.stringify(saved.path)+' ');
    }
}
$('file').onchange=run(e=>{const files=[...e.target.files];e.target.value='';return upload(files)});
$('session-files').onclick=run(async()=>{const target=opened;if(!target)return;
    const files=await request(query('/api/cc-files',{id:target.id,session:target.session}));if(opened!==target)return;
    $('file-list').replaceChildren(...files.map(file=>{const link=node('a','',file.name);
        link.href=query('/api/attachment',{id:target.id,session:target.session,attachment:file.id});link.download=file.name;
        const p=node('p');p.append(link);
        if(file.draft)p.append(button('移除草稿附件',async()=>{
            await request('/api/attachment-discard',{id:target.id,session:target.session,attachment:file.id});
            p.remove();
            if(opened===target){
                editor.value=editor.value.replaceAll('@'+JSON.stringify(file.path),'');
                editor.dispatchEvent(new Event('input'));
            }
        }));
        return p}));
    if(!files.length)$('file-list').textContent='当前会话没有上传的附件';$('files').showModal()});
const workspace=document.querySelector('.workspace');
workspace.ondragover=e=>e.preventDefault();
workspace.ondrop=e=>{e.preventDefault();run(upload)([...e.dataTransfer.files])};
workspace.addEventListener('paste',e=>{if(e.clipboardData.files.length){e.preventDefault();e.stopPropagation();run(upload)([...e.clipboardData.files])}},true);
function renderQuota(value){
    const usage=value?.usage||{};
    const display=k=>Number.isFinite(usage[k]?.utilization)?usage[k].utilization+'%':'—';
    for(const [id,key] of [['five-hour','five_hour'],['seven-day','seven_day']]){
        const entry=usage[key];
        $('detail-'+id).textContent=display(key);
        $('detail-'+id+'-bar').style.width=Number.isFinite(entry?.utilization)?Math.min(100,entry.utilization)+'%':'0%';
        $('detail-'+id+'-reset').textContent=entry?.resets_at?'重置 '+time(entry.resets_at):'';
    }
    $('desktop-usage-value').textContent=Number.isFinite(usage.five_hour?.utilization)?display('five_hour'):'用量';
    $('quota-status').textContent='五小时额度 '+display('five_hour')+' · 周额度 '+display('seven_day');
    renderResetCards(value);
}
$('quota-refresh').onclick=run(async()=>{
    $('quota-refresh').disabled=$('detail-refresh-quota').disabled=true;
    try{renderQuota(await request('/api/quota',{}))}
    finally{$('quota-refresh').disabled=$('detail-refresh-quota').disabled=false}
});
$('detail-refresh-quota').onclick=$('quota-refresh').onclick;
for(const [id,route] of [['reset-cards-open','direct'],['reset-cards-proxy','proxy'],['reset-cards-close','']]){
    const routes=(document.body.dataset.browserRoutes||'').split(' ').filter(Boolean);
    $(id).hidden=route?!routes.includes(route):!routes.length;
    $(id).onclick=run(async()=>{const tab=route?window.open('about:blank','_blank'):null;
        if(route&&!tab)throw Error('请允许打开 VPS 浏览器窗口');if(tab)tab.opener=null;
        try{const v=await request(route?'/api/reset-cards-browser':'/api/reset-cards-browser-close',{route});if(tab)tab.location.replace(v.url)}
        catch(e){tab?.close();throw e}});
}
$('settings-open').onclick=run(async()=>{
    const id=project,seq=selection;
    const {config:c,revision}=await request(query('/api/settings',{id}));
    if(id!==project||seq!==selection)return;
    settingsTarget={id,revision};
    $('auto-resume').checked=c.auto_resume_on_limit;$('resume-prompt').value=c.quota_resume_prompt;$('quota-settings').showModal()});
$('save-quota').onclick=run(async()=>{
    const target=settingsTarget;
    if(!target||target.id!==project||!$('quota-settings').open)return;
    try{
        await request('/api/cc-quota-settings',{...target,auto_resume_on_limit:$('auto-resume').checked,quota_resume_prompt:$('resume-prompt').value});
    }finally{if(settingsTarget===target)$('quota-settings').close()}
});
async function usagePoll(){try{if($('desktop-usage').matches(':popover-open')){current.usage_ledger=await request('/api/token-usage');renderTokenUsage()}}
    catch(e){toast(e.message)}finally{setTimeout(usagePoll,2500)}}
$('device').textContent='执行设备 · '+device;$('folder-device').textContent='执行设备 · '+device;
$('desktop-environment-name').textContent=device;

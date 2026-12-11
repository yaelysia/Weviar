'use strict';
const $ = id => document.getElementById(id);
const node = (tag,cls='',text='') => { const e=document.createElement(tag); e.className=cls; e.textContent=text; return e; };
const device=document.body.dataset.executionDevice||'执行设备';
const time=value=>value?new Date(value).toLocaleString('zh-CN'):'';
const current={usage_ledger:{}};
const url=new URL(location.href);
let project=url.searchParams.get('project')||'', opened=null, selection=0, listing=0, browsing=0;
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
    const response=await fetch(path,options), value=await response.json();
    if(!response.ok)throw Error(value.error||'请求失败');
    return value;
}
function run(fn){return (...args)=>Promise.resolve().then(()=>fn(...args)).catch(e=>toast(e.message))}
function button(text,fn,cls=''){const b=node('button',cls,text);b.type='button';b.onclick=run(fn);return b}
function query(path,params){return path+'?'+new URLSearchParams(params)}
function terminalApi(target,action,extra={}){return request('/api/cc-terminal',{...target,action,...extra})}
function resetView(){
    closeChat();
    selection++;opened=null;revision=null;term.reset();$('empty').hidden=false;$('title').textContent='选择会话';
    $('wait-row').hidden=true;
    $('translation').textContent='';setStatus('');$('detail-session').textContent='';setControls();
}
function setStatus(text,working=false){
    $('terminal-status').textContent=text;
    $('terminal-status').dataset.working=String(working);
    $('detail-status').textContent=text||'选择会话';
}
function setControls(){
    for(const b of [...document.querySelectorAll('[data-command],[data-key]'),$('mention'),$('attach'),$('session-files'),$('stop'),$('show-terminal')])b.disabled=!opened;
    $('new-session').disabled=$('settings-open').disabled=$('session-browser').disabled=!project;
    updateComposer();
}
function saveLocation(sid){
    const next=new URL(location.href);
    if(project)next.searchParams.set('project',project);
    if(sid)next.searchParams.set('session',sid);else next.searchParams.delete('session');
    history.replaceState(null,'',next);
}
async function selectProject(id,save=true){
    resetView();project=id;const p=projects.find(x=>x.id===id);
    $('project-name').textContent=p?.name||'Claude Code';
    restoreDraft();
    $('project-path').textContent=p?.workspace||'';$('projects').value=id;setControls();
    $('desktop-environment-path').textContent=p?.workspace||'';
    if(save)saveLocation(null);await listHistory();
}
async function loadProjects(preferred=project,save=true){
    const data=await request('/api/projects');projects=data.projects;
    $('projects').replaceChildren(...projects.map(p=>{
        const option=new Option(p.name,p.id);option.title=p.workspace;return option;
    }));
    const chosen=projects.find(p=>p.id===preferred)?.id||data.selected||projects[0]?.id||'';
    await selectProject(chosen,save);renderQuota(data.quota);
}
async function listHistory(){
    const seq=++listing,id=project;
    if(!id){historyRows=[];renderHistory('');return}
    const data=await request(query('/api/sessions',{id,refresh:'1'}));
    if(seq!==listing||id!==project)return;
    historyRows=data.sessions;
    renderHistory(data.warning||(!historyRows.length?'暂无会话':''));
    const selected=historyRows.find(row=>row.session_id===chat?.session);
    if(selected?.title)$('title').textContent=selected.title;
}
function sessionButton(row,detail=false,running=false){
    const id=row.project||project, label=row.title||row.session_id;
    const selected=id===project && row.session_id===chat?.session;
    const b=button('',async()=>{
        closeSidebar();
        if($('sessions-dialog').open)$('sessions-dialog').close();
        if(id!==project){
            await selectProject(id);
            if(project!==id)return;
        }
        if(!opened||opened.session!==row.session_id)await openSession(row.session_id,false,label);
    },'sidebar-session'+(selected?' active':''));
    b.title=[row.cwd,row.session_id].filter(Boolean).join('\n');
    b.setAttribute('aria-current',String(selected));
    const caption=node('span','session-caption',label);
    if(detail)caption.append(node('small','',row.cwd||row.session_id));
    if(running)caption.title=(projects.find(p=>p.id===id)?.name||id)+' · '+label;
    b.append(node('i','session-dot'+(running||row.alive?' running':'')),caption);
    return b;
}
function renderHistory(message=$('history-status').textContent){
    const status=$('history-status');
    status.textContent=message;status.hidden=!message;
    $('history').replaceChildren(...historyRows.map(row=>sessionButton(row)));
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
    $('running-sessions').replaceChildren(...rows.map(row=>sessionButton(row,true,true)));
}
function size(){
    const box=$('terminal'),screen=box.querySelector('.xterm-screen'),bounds=screen?.getBoundingClientRect();
    if(!bounds?.width||!bounds.height)return {cols:100,rows:30};
    return {cols:Math.max(12,Math.min(500,Math.floor(box.clientWidth/(bounds.width/term.cols)))),
        rows:Math.max(4,Math.min(300,Math.floor(box.clientHeight/(bounds.height/term.rows))))};
}
async function openSession(sid,fresh,title){
    if(!project)return;
    resetView();toast('');const seq=selection,id=project;
    openChat(id,sid,title);
    chat.newSession=fresh;
    setStatus('正在连接 Claude…');
    let data;
    try{data=await request('/api/cc-open',{id,session:sid,new:fresh,...size()})}
    catch(e){
        if(seq===selection&&id===project){chat.disconnected=true;setStatus('');toast(e.message);updateComposer()}
        return;
    }
    if(seq!==selection||id!==project)return;
    opened={id,session:data.session,terminal:data.terminal};revision=null;
    setStatus('正在就绪…');setControls();saveLocation(sid);closeSidebar();
    $('detail-session').textContent='会话 '+sid;
    refreshScreen();await resize();
    if(seq===selection){$('message-input').focus();run(listHistory)();run(refreshRunning)()}
}
async function resize(){
    const target=opened;if(!target)return;
    const {cols,rows}=size();if(cols!==term.cols||rows!==term.rows){
        term.resize(cols,rows);await terminalApi(target,'resize',{cols,rows});
    }
}
new ResizeObserver(run(resize)).observe($('terminal'));
function write(data){
    const target=opened;if(!target||!data)return;
    if(inputQueue?.target!==target)inputQueue={target,pending:[],sending:null,lastKeyAt:-Infinity};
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
        while(opened===queue.target&&queue.pending.length){
            const {data,group,afterPause}=queue.pending.shift();
            const quiet=performance.now()-queue.lastKeyAt>48;
            const preview=queue.pending.length===0 && (afterPause || quiet || (group && group!=='text'));
            const delivery=terminalApi(queue.target,'write',{data});
            if(preview){
                // Give the native TUI one paint, then read while the write
                // acknowledgement travels back. Bursts prioritize queued input.
                inputUntil=performance.now()+200;
                refreshScreen(24);
            }else inputUntil=0;
            await delivery;
            if(opened===queue.target)refreshScreen();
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
async function pollScreen(){
    let target=opened;
    const started=performance.now();
    readingScreen=true;screenRequested=false;nextScreenAt=Infinity;
    let delay=$('native-panel').inert?480:180;
    try{
        if(target&&!document.hidden){
            const frame=await terminalApi(target,'screen',{revision});
            if(opened===target){
                $('wait-row').hidden=!frame.quota_wait;
                if(frame.quota_wait)$('wait-status').textContent='等待五小时额度恢复 · '+time(frame.quota_wait*1000)+' 复查';
                if(frame.session&&frame.session!==target.session){
                    closeChat();
                    project=frame.project;opened={...target,id:project,session:frame.session};target=opened;
                    openChat(project,frame.session,'继续会话');saveLocation(frame.session);
                    const selected=projects.find(p=>p.id===project);
                    $('projects').value=project;$('project-name').textContent=selected?.name||'Claude Code';
                    $('project-path').textContent=$('desktop-environment-path').textContent=selected?.workspace||'';
                    $('detail-session').textContent='会话 '+frame.session;
                    run(listHistory)();run(refreshRunning)();
                }
                if(frame.ended){endChat();run(listHistory)();run(refreshRunning)()}
                else if(frame.revision!==revision && typeof frame.screen==='string'){
                    revision=frame.revision;
                    delay=$('native-panel').inert?200:32;
                    if(term.cols!==frame.cols||term.rows!==frame.rows)term.resize(frame.cols,frame.rows);
                    term.write(frame.screen,()=>{if(opened===target)observeFrame(frame)});
                }else observeFrame(frame);
            }
        }
        if(performance.now()<inputUntil)delay=Math.max(0,32-(performance.now()-started));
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
$('cancel-wait').onclick=run(()=>opened&&terminalApi(opened,'cancel-wait'));
for(const b of document.querySelectorAll('[data-close]'))b.onclick=()=>b.closest('dialog').close();
for(const b of document.querySelectorAll('[data-command]')){
    b.title='打开原生 /'+b.dataset.command;
    b.onclick=run(()=>sendChat('/'+b.dataset.command));
}
const keySequences={up:'\x1b[A',down:'\x1b[B',tab:'\t',mode:'\x1b[Z',esc:'\x1b',enter:'\r'};
for(const b of document.querySelectorAll('[data-key]'))b.onclick=()=>{write(keySequences[b.dataset.key]);term.focus()};
function commandList(){
    const q=$('command-search').value.toLowerCase();
    $('command-list').replaceChildren(...Object.entries(nativeCommandZh).filter(([name,h])=>(name+h.description).toLowerCase().includes(q))
        .map(([name,h])=>button('/'+name+'　'+h.description,()=>{$('commands').close();insertDraft('/'+name+' ')})));
}
$('commands-open').onclick=()=>{commandList();$('commands').showModal();$('command-search').focus()};$('command-search').oninput=commandList;
$('mention').onclick=()=>insertDraft('@');$('attach').onclick=()=>$('file').click();
async function upload(files){
    const target=opened;if(!target)return;
    for(const file of files){
        const data=await new Promise((resolve,reject)=>{const r=new FileReader();r.onload=()=>resolve(r.result.split(',')[1]);r.onerror=()=>reject(r.error);r.readAsDataURL(file)});
        const saved=await request('/api/cc-attachment',{...target,name:file.name,data});
        if(opened!==target)return;insertDraft('@'+JSON.stringify(saved.path)+' ');
    }
}
$('file').onchange=run(e=>{const files=[...e.target.files];e.target.value='';return upload(files)});
$('session-files').onclick=run(async()=>{const target=opened;if(!target)return;
    const files=await request(query('/api/cc-files',{id:target.id,session:target.session}));if(opened!==target)return;
    $('file-list').replaceChildren(...files.map(file=>{const link=node('a','',file.name);
        link.href=query('/api/attachment',{id:target.id,session:target.session,attachment:file.id});link.download=file.name;
        const p=node('p');p.append(link);return p}));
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
$('quota-refresh').onclick=run(async()=>renderQuota(await request('/api/quota',{})));
$('detail-refresh-quota').onclick=$('quota-refresh').onclick;
for(const [id,route] of [['reset-cards-open','direct'],['reset-cards-proxy','proxy'],['reset-cards-close','']]){
    const routes=(document.body.dataset.browserRoutes||'').split(' ').filter(Boolean);
    $(id).hidden=route?!routes.includes(route):!routes.length;
    $(id).onclick=run(async()=>{const tab=route?window.open('about:blank','_blank'):null;
        if(route&&!tab)throw Error('请允许打开 VPS 浏览器窗口');if(tab)tab.opener=null;
        try{const v=await request(route?'/api/reset-cards-browser':'/api/reset-cards-browser-close',{route});if(tab)tab.location.replace(v.url)}
        catch(e){tab?.close();throw e}});
}
$('settings-open').onclick=run(async()=>{const c=(await request(query('/api/settings',{id:project}))).config;
    $('auto-resume').checked=c.auto_resume_on_limit;$('resume-prompt').value=c.quota_resume_prompt;$('quota-settings').showModal()});
$('save-quota').onclick=run(async()=>{await request('/api/cc-quota-settings',{id:project,auto_resume_on_limit:$('auto-resume').checked,quota_resume_prompt:$('resume-prompt').value});$('quota-settings').close()});
async function usagePoll(){try{if($('desktop-usage').matches(':popover-open')){current.usage_ledger=await request('/api/token-usage');renderTokenUsage()}}
    catch(e){toast(e.message)}finally{setTimeout(usagePoll,2500)}}
$('device').textContent='执行设备 · '+device;$('folder-device').textContent='执行设备 · '+device;
$('desktop-environment-name').textContent=device;

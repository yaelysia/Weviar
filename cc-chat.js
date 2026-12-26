'use strict';

const editor=$('message-input'), panel=$('native-panel'), chatBox=$('chat');
const markdown=window.markdownit({html:false,linkify:true,breaks:true});
// External images in Markdown must not make browser requests on the user's behalf.
markdown.renderer.rules.image=(tokens,i)=>markdown.utils.escapeHtml(tokens[i].content||'图片');
let chat=null, suggestionTimer, suggestionIndex=-1, composerLoaded=false;

const draftVersions=new Map();
function draftKey(){
    return 'cc:draft:'+project+':'+(chat?.session||'new');
}
function rememberDraft(){
    if(!project||!composerLoaded)return;
    try{
        if(editor.value)sessionStorage.setItem(draftKey(),editor.value);
        else sessionStorage.removeItem(draftKey());
    }catch{}
}
function restoreDraft(){
    editor.value='';
    try{editor.value=sessionStorage.getItem(draftKey())||''}catch{}
    composerLoaded=true;
    updateComposer();
}
function savePending(view){
    try{
        if(view.pending.length&&view.claimed.size)sessionStorage.setItem(view.pendingKey+':used',JSON.stringify([...view.claimed]));
        else sessionStorage.removeItem(view.pendingKey+':used');
        if(view.pending.length)sessionStorage.setItem(view.pendingKey,JSON.stringify(view.pending));
        else sessionStorage.removeItem(view.pendingKey);
        return true;
    }catch{return false}
}
function readPending(pendingKey){
    let pending=[],claimed=new Set();
    try{
        const saved=JSON.parse(sessionStorage.getItem(pendingKey)||'[]');
        if(Array.isArray(saved))pending=saved.filter(entry=>typeof entry?.text==='string');
        claimed=new Set(JSON.parse(sessionStorage.getItem(pendingKey+':used')||'[]'));
    }catch{}
    return {pendingKey,pending,claimed};
}
function draftScope(){
    return {format:'cc-draft-1',device,project,session:chat?.session||null};
}
function importDraft(data){
    if(!project||connecting||chat?.sending||!data||Object.entries(draftScope()).some(([k,v])=>data[k]!==v))
        throw Error('请在原设备、项目和会话中导入对应的草稿');
    if(typeof data.text!=='string'||!Array.isArray(data.pending)||!Array.isArray(data.used)||
        data.pending.some(p=>typeof p?.text!=='string'||(p.cursor&&
            (!(p.cursor.source===null||typeof p.cursor.source==='string')||!Number.isSafeInteger(p.cursor.after)||p.cursor.after<0)))||
        data.used.some(id=>typeof id!=='string')||(!chat&&data.pending.length))throw Error('草稿文件格式无效');
    if(editor.value&&data.text&&editor.value!==data.text)throw Error('输入框已有其他草稿，请先导出或清空后再导入');
    if(chat){
        for(const p of data.pending){
            if(!chat.pending.some(e=>p.id?e.id===p.id:JSON.stringify(e)===JSON.stringify(p)))chat.pending.push(p);
        }
        for(const id of data.used)chat.claimed.add(id);
        if(!savePending(chat))throw Error('本机存储空间不足，请保留导出的文件');
        renderPending(chat);
        if(chat.after)run(()=>checkEarlierReceipts(chat,chat.after))();
    }
    if(data.text){
        editor.value=data.text;
        draftVersions.set(draftKey(),crypto.randomUUID());
    }
    rememberDraft();updateComposer();
    $('send-state').textContent='已导入本机草稿，未发送。请核对原生记录。';
}
$('draft-export').onclick=run(()=>{
    if(!editor.value&&!chat?.pending.length)throw Error('当前没有可导出的草稿');
    const payload={...draftScope(),text:editor.value,pending:chat?.pending||[],used:[...(chat?.claimed||[])]};
    const link=node('a');
    link.href=URL.createObjectURL(new Blob([JSON.stringify(payload)],{type:'application/json'}));
    link.download='Claude-'+(chat?.session||project)+'-草稿.json';
    link.click();setTimeout(()=>URL.revokeObjectURL(link.href),10000);
});
$('draft-import').onclick=()=>$('draft-file').click();
$('draft-file').onchange=run(async e=>{
    const file=e.target.files[0],seq=selection;
    e.target.value='';
    if(!file)return;
    const data=JSON.parse(await file.text());
    if(seq===selection)importDraft(data);
});
function settleDraft(attempt){
    if(draftVersions.get(attempt.key)!==attempt.version)return;
    try{
        if(sessionStorage.getItem(attempt.key)===attempt.text)sessionStorage.removeItem(attempt.key);
    }catch{}
    if(composerLoaded&&draftKey()===attempt.key&&editor.value===attempt.text){
        editor.value='';
        rememberDraft();updateComposer();
    }
}
function finishAttempt(view,entry,response){
    // The request belongs to this session even after the tab has switched views.
    const owner=chat?.pendingKey===view.pendingKey?chat:readPending(view.pendingKey);
    const index=owner.pending.findIndex(p=>p.id===entry.id);
    if(index<0)return false;
    if(response.accepted)owner.pending[index].cursor=response.cursor;
    else if(owner===view&&editor.value===entry.text&&!response.partial)owner.pending.splice(index,1);
    const saved=savePending(owner);
    if(saved&&response.accepted)settleDraft(entry);
    if(owner===chat&&owner!==view){
        renderPending(owner);
        if(response.accepted&&owner.after)run(()=>checkEarlierReceipts(owner,owner.after))();
    }
    return saved;
}
function renderPending(view){
    const box=$('pending');
    box.hidden=!view.pending.length;
    box.replaceChildren(...view.pending.map(entry=>{
        const row=node('div','unconfirmed-message');
        const preview=node('span','',entry.text);
        preview.title=entry.text;
        row.append(node('span','',entry.cursor?'已送入终端，等待 Claude 接收':'交付待核对'),preview,button('取回草稿',()=>{
            if(chat!==view||!view.pending.includes(entry))return;
            if(editor.value && editor.value!==entry.text){toast('输入框已有草稿，请先保存或清空再取回');return}
            editor.value=entry.text;editor.dispatchEvent(new Event('input'));editor.focus();
            view.pending.splice(view.pending.indexOf(entry),1);
            savePending(view);renderPending(view);
            $('send-state').textContent='已取回，请核对原生记录后再发送';
        },'button small'));
        return row;
    }));
}
function confirmPending(view,item,source){
    const receipt=item.native_uuid||item.id;
    if(item.kind!=='user'||!receipt||view.claimed.has(receipt)||!Number.isInteger(item.position))return;
    const index=view.pending.findIndex(({cursor,text})=>cursor&&
        (cursor.source===null||cursor.source===source||source?.startsWith(cursor.source+'@'))&&
        item.position>=cursor.after&&item.text.trim()===text.trim());
    if(index<0)return;
    view.claimed.add(receipt);
    view.pending.splice(index,1);
    savePending(view);renderPending(view);
    $('send-state').textContent='已在原生会话中确认';
}
async function checkEarlierReceipts(view,before){
    // A reload starts at the tail. Check the missing interval without
    // rendering older pages or submitting anything to the terminal.
    const entries=view.pending.filter(e=>e.cursor&&e.cursor.after<before);
    if(!entries.length)return;
    let {source,after}=entries.reduce((a,b)=>a.cursor.after<b.cursor.after?a:b).cursor;
    source=source||view.source;
    if(!source)return;
    while(chat===view&&after<before&&entries.some(e=>view.pending.includes(e))){
        const page=await request(query('/api/cc-messages',{id:view.id,session:view.session,source,after}));
        if(chat!==view||page.reset||!page.source||page.after<=after)return;
        for(const item of page.messages){
            if(item.kind==='user'&&item.position<before)confirmPending(view,item,page.source);
        }
        source=page.source;after=page.after;
    }
}
function updateComposer(){
    editor.disabled=!project||connecting;
    editor.style.height='auto';
    editor.style.height=editor.scrollHeight+'px';
    $('send-button').disabled=editor.disabled||!editor.value.trim()||Boolean(chat&&(!opened||chat.sending));
    $('resume-chat').hidden=!chat?.disconnected;
}
function insertDraft(text,start=editor.selectionStart,end=editor.selectionEnd){
    editor.setRangeText(text,start,end,'end');
    editor.focus();
    editor.dispatchEvent(new Event('input'));
}
function closeChat(){
    rememberDraft();
    composerLoaded=false;
    if(chat)clearTimeout(chat.timer);
    chat=null;
    clearNotifications();
    $('jump-latest').hidden=true;
    hideSuggestions();
    hideNative(false);
    $('messages').replaceChildren();
    $('pending').hidden=$('earlier').hidden=true;
    $('follow').checked=true;
    $('send-state').textContent='';
}
function openChat(id,session,title){
    const pendingKey='cc:pending:'+id+':'+session;
    chat={id,session,seen:new Set(),after:0,before:0,source:null,ready:false,starting:true,
        ...readPending(pendingKey),arrivals:[]};
    $('title').textContent=title||'Claude Code';
    $('empty').hidden=true;
    restoreDraft();
    renderPending(chat);
    readChat();
}
function endChat(){
    if(!chat)return;
    closeKeyStream();
    opened=null;
    clearNotifications();
    chat.disconnected=true;
    hideNative(false);setControls();saveLocation(null);
    setStatus('已结束');
    $('send-state').textContent='会话历史已保留';
    readChat();
}
$('resume-chat').onclick=run(()=>chat&&openSession(chat.session,false,$('title').textContent));

function copyButton(label,text){
    const b=button('',()=>copyValue(b,text),'icon-button copy-button');
    b.title=label;b.setAttribute('aria-label',label);b.append(icon('copy'));return b;
}
function notificationElement(text){
    if(!text.startsWith('GitHub 事件通知。')&&!text.startsWith('织域通知。'))return;
    let entry;
    try{entry=JSON.parse(text.slice(text.indexOf('\n')+1))}catch{return}
    const task=value=>typeof value?.task==='object'&&value.task,github=value=>typeof value?.repo==='string'&&typeof value.event==='string';
    if(Array.isArray(entry?.notices)){
        const labels=entry.notices.flatMap(item=>task(item)?[eventLabel(item)]:
            github(item)&&Array.isArray(item.events)?item.events.map(event=>eventLabel({...event,repo:item.repo,event:item.event})):[]);
        if(!labels.length)return;
        const box=node('div','native-notice'),list=node('details');
        list.append(node('summary','','通知 · 合并 '+labels.length+' 条'),...labels.map(label=>node('div','',label)));
        box.append(list);return box;
    }
    if(task(entry))return node('div','native-notice',eventLabel(entry));
    if(!entry?.watch_id||!entry.delivery_id||!github(entry))return;
    return node('div','native-notice','GitHub · '+eventLabel(entry));
}
function appendTool(fragment,item){
    let group=fragment.lastElementChild;
    if(!group?.classList.contains('tool-group')){
        group=node('details','tool-group');
        group.append(node('summary'),node('div','tool-group-body'));fragment.append(group);
    }
    const list=group.lastElementChild;
    list.append(node('div','message tool',item.text));
    group.firstElementChild.textContent=list.childElementCount===1?'使用工具 · '+item.text:
        '使用了 '+list.childElementCount+' 次工具 · '+list.firstChild.textContent+' 等';
}
function messageElement(item){
    if(item.kind==='notice')return node('div','native-notice',item.text);
    const assistant=item.kind==='assistant';
    const notice=!assistant&&notificationElement(item.text||'');
    if(notice)return notice;
    const article=node('article','message '+(assistant?'assistant':'user'));
    const author=node('div','author');
    if(assistant)author.append(icon('spark'));
    author.append(node('strong','',assistant?'Claude':'你'));
    if(item.at){
        const date=new Date(item.at);
        if(!Number.isNaN(date.getTime())){
            const stamp=node('time','time',date.toLocaleTimeString('zh-CN',{hour:'2-digit',minute:'2-digit'}));
            stamp.title=time(item.at);author.append(stamp);
        }
    }
    if(item.text)author.append(copyButton('复制消息',item.text));
    const body=node('div','body');
    if(assistant){
        body.innerHTML=markdown.render(item.text||'');
        for(const link of body.querySelectorAll('a')){
            if(!/^https?:\/\//i.test(link.getAttribute('href')||''))link.removeAttribute('href');
            else {link.target='_blank';link.rel='noopener noreferrer'}
        }
        for(const pre of body.querySelectorAll('pre')){
            const code=pre.querySelector('code');
            if(!code)continue;
            const block=node('div','code-block'),bar=node('div','code-heading');
            bar.append(node('span','',code.className.match(/language-([^\s]+)/)?.[1]||'代码'),copyButton('复制代码',code.textContent));
            pre.replaceWith(block);block.append(bar,pre);
        }
    }else body.textContent=item.text;
    for(const image of item.native_images||[]){
        if(!/^image\/(jpeg|png|gif|webp)$/.test(image.media_type)||!image.data)continue;
        const img=node('img');img.alt='会话图片';img.loading='lazy';
        img.src='data:'+image.media_type+';base64,'+image.data;
        body.append(img);
    }
    article.append(author,body);
    return article;
}

async function readChat(older=false){
    const view=chat;
    if(!view||view.reading)return;
    view.reading=true;
    clearTimeout(view.timer);
    const params={id:view.id,session:view.session};
    if(view.source){
        params.source=view.source;
        if(older)params.before=view.before;
        else params.after=view.after;
    }
    try{
        const page=await request(query('/api/cc-messages',params));
        if(chat!==view)return;
        const list=$('messages'), previousHeight=chatBox.scrollHeight, top=chatBox.scrollTop;
        if(page.reset){list.replaceChildren();view.seen.clear()}
        const fragment=document.createDocumentFragment(),rendered=new Map();
        for(const item of page.messages){
            if(view.seen.has(item.id)||rendered.has(item.id))continue;
            try{
                if(item.kind==='tool')appendTool(fragment,item);
                else {
                    const last=fragment.lastElementChild||(!older&&list.lastElementChild);
                    if(!(item.kind==='notice'&&last?.classList.contains('native-notice')&&last.textContent===item.text))
                        fragment.append(messageElement(item));
                }
            }catch{
                fragment.append(node('div','message render-fallback',item.text||'这条消息无法显示'));
            }
            rendered.set(item.id,item);
        }
        const changed=fragment.childElementCount>0;
        if(older&&!page.reset)list.prepend(fragment);
        else {
            const last=list.lastElementChild,first=fragment.firstElementChild;
            if(last?.classList.contains('tool-group')&&first?.classList.contains('tool-group')){
                const tools=last.lastElementChild;
                tools.append(...first.lastElementChild.childNodes);
                last.firstElementChild.textContent='使用了 '+tools.childElementCount+' 次工具 · '+tools.firstChild.textContent+' 等';
                first.remove();
            }
            list.append(fragment);
        }
        for(const item of rendered.values()){
            view.seen.add(item.id);
            if(item.kind==='user'){
                if(view.sending)view.arrivals.push([item,page.source]);
                confirmPending(view,item,page.source);
            }
        }
        if(!older||page.reset)view.after=page.after;
        if(page.before!==undefined)view.before=page.before;
        const checkEarlier=(!view.source||page.reset)&&view.pending.length&&page.before;
        view.source=page.source;
        $('earlier').hidden=!view.before;
        $('empty').hidden=Boolean(list.childElementCount||view.pending.length);
        if(older&&!page.reset)chatBox.scrollTop=top+chatBox.scrollHeight-previousHeight;
        else if(changed&&$('follow').checked)chatBox.scrollTop=chatBox.scrollHeight;
        if(changed&&!older&&view.newSession){
            view.newSession=false;
            run(listHistory)();
        }
        if(checkEarlier)view.checkBefore=page.before;
        if(view.checkBefore){
            await checkEarlierReceipts(view,view.checkBefore);
            view.checkBefore=0;
        }
    }catch(e){
        if(chat===view)$('send-state').textContent='读取会话记录失败，正在重试 · '+e.message;
    }finally{
        view.reading=false;
        if(chat===view&&!view.disconnected){
            const interval=document.hidden?5000:view.pending.length||view.busy?500:1800;
            const deadline=performance.now()+4000;
            view.timer=setTimeout(function poll(){
                if(chat!==view||view.disconnected)return;
                if(keyStream?.ready&&!panel.inert&&performance.now()<deadline&&performance.now()-keyStream.lastKeyAt<700){
                    view.timer=setTimeout(poll,750);
                    return;
                }
                readChat();
            },interval);
        }
    }
}
$('earlier').onclick=()=>readChat(true);
chatBox.addEventListener('scroll',()=>{
    $('follow').checked=chatBox.scrollHeight-chatBox.scrollTop-chatBox.clientHeight<48;
    $('jump-latest').hidden=$('follow').checked;
});
function jumpLatest(){
    $('follow').checked=true;$('jump-latest').hidden=true;
    chatBox.scrollTop=chatBox.scrollHeight;
}
$('jump-latest').onclick=jumpLatest;
$('follow').onchange=()=>{if($('follow').checked)jumpLatest()};
new ResizeObserver(()=>{if(chat&&$('follow').checked)jumpLatest()}).observe(chatBox);

function showNative(hint='',automatic=false){
    if(!opened)return;
    panel.inert=false;panel.classList.add('open');
    $('show-terminal').setAttribute('aria-expanded','true');
    $('translation').textContent=hint||helpForScreen()||'方向键选择 · Enter 确认 · Esc 返回';
    chat.automatic=automatic;
    refreshScreen();
    if(!automatic)term.focus();
}
function hideNative(focus=true){
    if(chat)chat.dismissed=!chat.ready;
    panel.classList.remove('open');panel.inert=true;
    $('show-terminal').setAttribute('aria-expanded','false');
    if(focus)editor.focus();
}
$('show-terminal').onclick=()=>panel.inert?showNative():hideNative();
$('hide-terminal').onclick=()=>hideNative();
function observeFrame(frame){
    if(!chat||!opened)return;
    if(frame.status)chat.busy=frame.status==='busy';
    if(frame.status||frame.prompt_ready!==undefined)chat.observed=true;
    if(frame.prompt_ready!==undefined){
        const wasReady=chat.ready;
        chat.ready=frame.prompt_ready;
        if(chat.ready){
            chat.starting=false;
            chat.dismissed=false;
            if(!wasReady&&chat.automatic&&!panel.inert)hideNative(panel.contains(document.activeElement));
        }else{
            const hint=helpForScreen();
            if(hint&&!hint.startsWith('Shift+Tab')&&!chat.dismissed&&panel.inert){
                chat.starting=false;
                showNative(hint,true);
            }
        }
        if(!panel.inert)$('translation').textContent=helpForScreen()||'方向键选择 · Enter 确认 · Esc 返回';
    }
    setStatus(chat.busy?'Claude 正在处理…':chat.ready?'已连接':chat.observed?'等待操作':'连接中…',chat.busy||chat.ready);
}
async function sendChat(command){
    const text=command||editor.value;
    if(!project||connecting||!text.trim()||chat?.sending)return;
    hideSuggestions();toast('');
    if(!chat){
        const id=project;
        const sid=crypto.randomUUID();
        await openSession(sid,true,'新会话');
        if(project!==id||chat?.session!==sid)return;
        if(!command){
            if(editor.value && editor.value!==text)return;
            editor.value=text;
            if(opened)try{sessionStorage.removeItem('cc:draft:'+project+':new')}catch{}
            rememberDraft();
        }
    }
    const target=opened,view=chat;
    if(!target||!view)return;
    view.sending=true;updateComposer();
    $('send-state').textContent='正在发送…';
    try{
        if($('actions').matches(':popover-open'))$('actions').hidePopover();
        const deadline=performance.now()+10000;
        while(view.starting&&target===opened&&panel.inert&&performance.now()<deadline){
            await new Promise(resolve=>setTimeout(resolve,60));
        }
        if(inputQueue?.target===target)await inputQueue.sending;
        if(target!==opened||connecting)return;
        if(inputQueue?.target===target&&inputQueue.uncertain){
            $('send-state').textContent='原生输入未确认，请核对终端后重新接回。';
            return;
        }
        if(!command&&editor.value!==text){
            $('send-state').textContent='草稿有改动，请确认后发送';
            return;
        }
        if(!panel.inert&&!view.ready){
            $('send-state').textContent='请先完成原生交互，再发送草稿';
            return;
        }
        const normalMessage=!command&&!terminalSlashCommand(text);
        const attempt={key:draftKey(),version:draftVersions.get(draftKey()),text};
        const entry=normalMessage?{id:crypto.randomUUID(),...attempt}:null;
        if(entry){view.pending.push(entry);savePending(view)}
        const response=await terminalApi(target,'message',normalMessage?{text}:{text,preview:revision});
        const saved=entry&&finishAttempt(view,entry,response);
        if(!entry&&!command&&response.accepted)settleDraft(attempt);
        if(target!==opened)return;
        if(!response.accepted){
            const hint=response.partial?'可能已部分输入，请核对原生输入框，勿直接重发或按回车。':'请先核对终端里的提示或已有输入。';
            $('send-state').textContent='草稿已保留，'+hint;
            showNative(hint,true);
            return;
        }
        if(!normalMessage){
            showNative('正在打开原生命令…');
            view.automatic=true;
            paintFrame(target,response.preview);
            $('send-state').textContent='已交给 Claude Code';
        }else{
            if(!panel.inert)hideNative(false);
            $('send-state').textContent=saved?'已送入终端，等待原生会话确认':'浏览器无法保存，请保留草稿并核对原生记录';
            renderPending(view);$('empty').hidden=true;
            // A poll can observe the new log line before the write response arrives.
            for(const [item,source] of view.arrivals)confirmPending(view,item,source);
            $('follow').checked=true;chatBox.scrollTop=chatBox.scrollHeight;
            editor.focus();
        }
        refreshScreen();readChat();
    }catch(e){
        if(target===opened){
            $('send-state').textContent='交付未确认，可能已部分输入。请核对原生终端，勿直接重发 · '+e.message;
        }
    }finally{
        view.sending=false;view.arrivals=[];
        if(chat===view){renderPending(view);updateComposer()}
    }
}
$('message-form').onsubmit=event=>{event.preventDefault();run(()=>sendChat())()};

function hideSuggestions(){
    clearTimeout(suggestionTimer);
    suggestionIndex=-1;
    $('suggestions').hidden=true;
}
function suggest(){
    hideSuggestions();
    const text=editor.value,caret=editor.selectionStart,scope=opened;
    const match=/(?:^|\s)@([^\s"]*)$/.exec(text.slice(0,caret));
    const slash=/^\/([^\s/]*)$/.exec(text.slice(0,caret));
    if(!slash&&(!match||!scope))return;
    suggestionTimer=setTimeout(run(async()=>{
        let items;
        if(slash){
            items=terminalCommandHelp.filter(([name,h])=>(name+h.description).includes(slash[1]))
                .map(([name,h])=>['/'+name+'　'+h.description,'/'+name+' ']);
        }else{
            const data=await request(query('/api/file-suggestions',{id:scope.id,session:scope.session,query:match[1]}));
            items=data.files.map(path=>[path,'@'+(/[\s"\\]/.test(path)?JSON.stringify(path):path)+' ']);
        }
        if(scope!==opened||text!==editor.value||caret!==editor.selectionStart||document.activeElement!==editor)return;
        const list=$('suggestions');
        list.replaceChildren(...items.slice(0,40).map(([label,value])=>button(label,()=>{
            insertDraft(value,caret-(slash||match)[1].length-1,caret);hideSuggestions();
        })));
        list.hidden=!list.childElementCount;
    }),slash?0:150);
}
editor.oninput=e=>{draftVersions.set(draftKey(),crypto.randomUUID());rememberDraft();updateComposer();if(!e.isComposing)suggest()};
editor.onkeydown=e=>{
    if(e.isComposing||e.keyCode===229)return;
    const list=$('suggestions');
    if(!list.hidden){
        if(e.key==='Escape'){e.preventDefault();hideSuggestions();return}
        if(['ArrowDown','ArrowUp'].includes(e.key)){
            e.preventDefault();
            const count=list.children.length;
            suggestionIndex=(suggestionIndex+(e.key==='ArrowDown'?1:-1)+count)%count;
            Array.from(list.children).forEach((b,i)=>b.classList.toggle('active',i===suggestionIndex));
            list.children[suggestionIndex].scrollIntoView({block:'nearest'});
            return;
        }
        if(e.key==='Tab'||(e.key==='Enter'&&suggestionIndex>=0)){
            e.preventDefault();list.children[Math.max(suggestionIndex,0)].click();return;
        }
    }
    if(e.key==='Enter'&&!e.shiftKey){
        e.preventDefault();
        if(!e.repeat)run(()=>sendChat())();
    }
};
document.addEventListener('pointerdown',e=>{
    if(e.target!==editor&&!$('suggestions').contains(e.target))hideSuggestions();
});
setControls();
run(async()=>{
    const sid=url.searchParams.get('session'),id=project;
    await loadProjects(project,false,Boolean(sid));
    if(sid&&id===project)await openSession(sid,false,'继续会话');
    else run(refreshRunning)();
})();
setInterval(()=>{if(!document.hidden)run(refreshRunning)()},10000);
pollScreen();setTimeout(usagePoll,2500);

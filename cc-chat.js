'use strict';

const editor=$('message-input'), panel=$('native-panel'), chatBox=$('chat');
const markdown=window.markdownit({html:false,linkify:true,breaks:true});
// External images in Markdown must not make browser requests on the user's behalf.
markdown.renderer.rules.image=(tokens,i)=>markdown.utils.escapeHtml(tokens[i].content||'图片');
let chat=null, suggestionTimer, suggestionIndex=-1, composerLoaded=false;

function draftKey(){
    return 'cc:draft:'+project+':'+(chat?.session||'new');
}
function rememberDraft(){
    if(!project||!composerLoaded)return;
    // While a write is in flight the editor may already contain the next
    // draft. Preserve the first message before replacing its only copy.
    if(chat?.attempt && editor.value!==chat.attempt.text&&!chat.pending.includes(chat.attempt)){
        chat.pending.push(chat.attempt);
        savePending(chat);
    }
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
        if(view.pending.length)sessionStorage.setItem(view.pendingKey,JSON.stringify(view.pending));
        else sessionStorage.removeItem(view.pendingKey);
        return true;
    }catch{return false}
}
function renderPending(view){
    const box=$('pending');
    box.hidden=!view.pending.length;
    box.replaceChildren(...view.pending.map(entry=>{
        const row=node('div','unconfirmed-message');
        const preview=node('span','',entry.text);
        preview.title=entry.text;
        row.append(node('span','','未确认收到'),preview,button('取回草稿',()=>{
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
    if(item.kind!=='user'||!Number.isInteger(item.position))return;
    const index=view.pending.findIndex(({cursor,text})=>cursor&&
        (cursor.source===null||cursor.source===source)&&item.position>=cursor.after&&item.text.trim()===text.trim());
    if(index<0)return;
    view.pending.splice(index,1);
    savePending(view);renderPending(view);
    $('send-state').textContent='已在原生会话中确认';
}
function updateComposer(){
    editor.disabled=!project;
    editor.style.height='auto';
    editor.style.height=editor.scrollHeight+'px';
    $('send-button').disabled=!project||!editor.value.trim()||Boolean(chat&&(!opened||chat.sending));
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
    let pending=[];
    try{
        const saved=JSON.parse(sessionStorage.getItem(pendingKey)||'[]');
        if(Array.isArray(saved))pending=saved.filter(entry=>typeof entry?.text==='string');
    }catch{}
    chat={id,session,seen:new Set(),after:0,before:0,source:null,ready:false,starting:true,
        pendingKey,pending,arrivals:[]};
    $('title').textContent=title||'Claude Code';
    $('empty').hidden=true;
    restoreDraft();
    renderPending(chat);
    readChat();
}
function endChat(){
    if(!chat)return;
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
    if(!text.startsWith('GitHub 事件通知。'))return;
    let entry;
    try{entry=JSON.parse(text.slice(text.indexOf('\n')+1))}catch{return}
    if(!entry?.watch_id||!entry.delivery_id||typeof entry.repo!=='string'||typeof entry.event!=='string')return;
    const details=node('details','event-summary');
    details.append(node('summary','',eventLabel(entry)),node('pre','',text));
    return details;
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
    const assistant=item.kind==='assistant';
    const notice=!assistant&&notificationElement(item.text||'');
    const article=node('article','message '+(assistant?'assistant':'user'));
    const author=node('div','author');
    if(assistant)author.append(icon('spark'));
    author.append(node('strong','',assistant?'Claude':notice?'GitHub 通知':'你'));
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
    }else if(notice)body.append(notice);
    else body.textContent=item.text;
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
        const fragment=document.createDocumentFragment();
        for(const item of page.messages){
            if(view.seen.has(item.id))continue;
            view.seen.add(item.id);
            if(item.kind==='tool')appendTool(fragment,item);
            else fragment.append(messageElement(item));
            if(item.kind==='user'){
                if(view.sending)view.arrivals.push([item,page.source]);
                confirmPending(view,item,page.source);
            }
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
        if(!older||page.reset)view.after=page.after;
        if(page.before!==undefined)view.before=page.before;
        view.source=page.source;
        $('earlier').hidden=!view.before;
        $('empty').hidden=Boolean(list.childElementCount||view.pending.length);
        if(older&&!page.reset)chatBox.scrollTop=top+chatBox.scrollHeight-previousHeight;
        else if(changed&&$('follow').checked)chatBox.scrollTop=chatBox.scrollHeight;
        if(changed&&!older&&view.newSession){
            view.newSession=false;
            run(listHistory)();
        }
    }catch(e){
        if(chat===view)$('send-state').textContent='读取会话记录失败，正在重试 · '+e.message;
    }finally{
        view.reading=false;
        if(chat===view&&!view.disconnected){
            const interval=document.hidden?5000:view.pending.length||view.busy?500:1800;
            view.timer=setTimeout(()=>readChat(),interval);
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
    chat.busy=frame.status==='busy';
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
    setStatus(chat.busy?'Claude 正在处理…':chat.ready?'已连接':panel.inert?'连接中…':'等待操作',chat.busy||chat.ready);
}
async function sendChat(command){
    const text=command||editor.value;
    if(!project||!text.trim()||chat?.sending)return;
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
        if(target!==opened)return;
        if(!command&&editor.value!==text){
            $('send-state').textContent='草稿有改动，请确认后发送';
            return;
        }
        if(!panel.inert){
            $('send-state').textContent='请先完成原生交互，再发送草稿';
            return;
        }
        const normalMessage=!command&&!text.trimStart().startsWith('/');
        if(normalMessage)view.attempt={text};
        const response=await terminalApi(target,'message',{text});
        if(target!==opened)return;
        if(!response.accepted){
            $('send-state').textContent='草稿已保留，请先完成原生交互';
            showNative('请先核对终端里的提示或已有输入。',true);
            return;
        }
        if(!normalMessage){
            if(!command&&editor.value===text){editor.value='';rememberDraft()}
            showNative('正在打开原生命令…');
            view.automatic=true;
            $('send-state').textContent='已交给 Claude Code';
        }else{
            const entry=view.attempt;
            view.attempt=null;
            entry.cursor=response.cursor;
            if(!view.pending.includes(entry))view.pending.push(entry);
            const saved=savePending(view);
            if(saved&&editor.value===text){editor.value='';rememberDraft()}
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
            $('send-state').textContent='交付未确认，已保留草稿，请核对后再发送 · '+e.message;
        }
    }finally{
        view.attempt=null;view.sending=false;view.arrivals=[];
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
            items=Object.entries(nativeCommandZh).filter(([name,h])=>(name+h.description).includes(slash[1]))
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
editor.oninput=e=>{rememberDraft();updateComposer();if(!e.isComposing)suggest()};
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
    await loadProjects(project,false);
    run(refreshRunning)();
    if(sid&&id===project)await openSession(sid,false,'继续会话');
})();
setInterval(()=>{if(!document.hidden)run(refreshRunning)()},10000);
pollScreen();setTimeout(usagePoll,2500);

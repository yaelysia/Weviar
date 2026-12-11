'use strict';

const editor=$('message-input'), panel=$('native-panel'), chatBox=$('chat');
const markdown=window.markdownit({html:false,linkify:true,breaks:true});
// External images in Markdown must not make browser requests on the user's behalf.
markdown.renderer.rules.image=(tokens,i)=>markdown.utils.escapeHtml(tokens[i].content||'图片');
let chat=null, suggestionTimer, suggestionIndex=-1;

function draftKey(){
    return 'cc:draft:'+project+':'+(chat?.session||'new');
}
function rememberDraft(){
    if(!project)return;
    try{
        if(editor.value)sessionStorage.setItem(draftKey(),editor.value);
        else sessionStorage.removeItem(draftKey());
    }catch{}
}
function restoreDraft(){
    editor.value='';
    try{editor.value=sessionStorage.getItem(draftKey())||''}catch{}
    updateComposer();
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
    if(chat)clearTimeout(chat.timer);
    chat=null;
    hideSuggestions();
    hideNative(false);
    $('messages').replaceChildren();
    $('pending').hidden=$('earlier').hidden=true;
    $('follow').checked=true;
    $('send-state').textContent='Enter 发送 · Shift + Enter 换行';
}
function openChat(id,session,title){
    chat={id,session,seen:new Set(),after:0,before:0,source:null,ready:false,starting:true};
    $('title').textContent=title||'Claude Code';
    $('empty').hidden=true;
    restoreDraft();
    readChat();
}
function endChat(){
    if(!chat)return;
    opened=null;
    chat.disconnected=true;
    hideNative(false);setControls();saveLocation(null);
    $('terminal-status').textContent='已结束';
    $('send-state').textContent='会话历史已保留';
    readChat();
}
$('resume-chat').onclick=run(()=>chat&&openSession(chat.session,false,$('title').textContent));

function messageElement(item){
    if(item.kind==='tool')return node('div','tool-row','使用工具 · '+item.text);
    const assistant=item.kind==='assistant';
    const article=node('article','message '+(assistant?'assistant':'user'));
    const author=node('div','author',assistant?'Claude':'你');
    if(item.at){
        const date=new Date(item.at);
        if(!Number.isNaN(date.getTime())){
            const stamp=node('time','time',date.toLocaleTimeString('zh-CN',{hour:'2-digit',minute:'2-digit'}));
            stamp.title=time(item.at);author.append(stamp);
        }
    }
    const body=node('div','message-body');
    if(assistant){
        body.innerHTML=markdown.render(item.text||'');
        for(const link of body.querySelectorAll('a')){
            if(!/^https?:\/\//i.test(link.getAttribute('href')||''))link.removeAttribute('href');
            else {link.target='_blank';link.rel='noopener noreferrer'}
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
        const fragment=document.createDocumentFragment();
        for(const item of page.messages){
            if(view.seen.has(item.id))continue;
            view.seen.add(item.id);
            fragment.append(messageElement(item));
            if(!older && item.kind==='user' && view.pendingText && item.text.trim()===view.pendingText.trim()){
                view.pendingText=null;
                $('pending').hidden=true;
                $('send-state').textContent='已在原生会话中确认';
            }
        }
        const changed=fragment.childElementCount>0;
        if(older&&!page.reset)list.prepend(fragment);
        else list.append(fragment);
        if(!older||page.reset)view.after=page.after;
        if(page.before!==undefined)view.before=page.before;
        view.source=page.source;
        $('earlier').hidden=!view.before;
        $('empty').hidden=Boolean(list.childElementCount||view.pendingText);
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
            const interval=document.hidden?5000:view.pendingText||view.busy?500:1800;
            view.timer=setTimeout(()=>readChat(),interval);
        }
    }
}
$('earlier').onclick=()=>readChat(true);
chatBox.addEventListener('scroll',()=>{
    $('follow').checked=chatBox.scrollHeight-chatBox.scrollTop-chatBox.clientHeight<48;
});
$('follow').onchange=()=>{if($('follow').checked)chatBox.scrollTop=chatBox.scrollHeight};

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
    $('terminal-status').textContent=chat.busy?'Claude 正在处理…':chat.ready?'已连接':panel.inert?'连接中…':'等待操作';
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
            try{sessionStorage.removeItem('cc:draft:'+project+':new')}catch{}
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
        if(normalMessage)view.pendingText=text;
        const response=await terminalApi(target,'message',{text});
        if(target!==opened)return;
        if(!response.accepted){
            view.pendingText=null;
            $('send-state').textContent='草稿已保留，请先完成原生交互';
            showNative('请先核对终端里的提示或已有输入。',true);
            return;
        }
        if(!command&&editor.value===text){editor.value='';rememberDraft()}
        if(!normalMessage){
            showNative('正在打开原生命令…');
            view.automatic=true;
            $('send-state').textContent='已交给 Claude Code';
        }else{
            $('pending').textContent='正在等待 Claude 确认收到消息…';
            $('pending').hidden=!view.pendingText;$('empty').hidden=true;
            $('send-state').textContent=view.pendingText?'已送入原生终端':'已在原生会话中确认';
            $('follow').checked=true;chatBox.scrollTop=chatBox.scrollHeight;
            editor.focus();
        }
        refreshScreen();readChat();
    }catch(e){
        if(target===opened){
            view.pendingText=null;
            $('send-state').textContent='交付未确认，已保留草稿，请核对后再发送 · '+e.message;
        }
    }finally{
        view.sending=false;
        if(chat===view)updateComposer();
    }
}
$('send-button').onclick=run(()=>sendChat());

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
    if(innerWidth<=720&&!$('sidebar').contains(e.target)&&e.target!==$('sidebar-toggle'))document.body.classList.add('compact');
});
if(innerWidth<=720)document.body.classList.add('compact');
setControls();
run(async()=>{
    const sid=url.searchParams.get('session'),id=project;
    await loadProjects(project,false);
    if(sid&&id===project)await openSession(sid,false,'继续会话');
})();
pollScreen();setTimeout(usagePoll,2500);

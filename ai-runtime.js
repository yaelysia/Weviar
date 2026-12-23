'use strict';
window.initAiRuntime = function initAiRuntime(request) {
    const root = document.getElementById('aiRuntime');
    if (!root || root.childElementCount) return;
    const open = document.createElement('button');
    open.textContent = '中控 AI';
    root.append(open);
    const dialog = document.createElement('dialog');
    dialog.className = 'ai-dialog';
    dialog.setAttribute('aria-label','织域中控 AI');
    dialog.innerHTML = `<div class="ai-shell">
        <div class="ai-row"><strong>织域中控 AI</strong>
            <select aria-label="历史会话"></select>
            <button data-op="new">新会话</button><button data-op="close" aria-label="关闭">×</button></div>
        <div class="ai-log" tabindex="0"></div>
        <div class="ai-hint" role="status"></div>
        <textarea placeholder="输入目标，Ctrl + Enter 发送" aria-label="消息" rows="3"></textarea>
        <div class="ai-row ai-actions">
          <button data-op="stop">停止</button><button data-op="resume">恢复</button>
          <button data-op="correct">立即纠正</button><button data-op="send">发送</button>
        </div></div>`;
    document.body.append(dialog);
    const el = selector => dialog.querySelector(selector);
    const btn = op => el('[data-op="'+op+'"]');
    const input = el('textarea'), list = el('select'), log = el('.ai-log'), hint = el('.ai-hint');
    const names = {Running:'处理中',WaitingModel:'正在推理',WaitingTool:'查询工具',Paused:'已暂停',Completed:'已完成',Cancelled:'已停止',Failed:'失败'};
    const active = () => ['Running','WaitingModel','WaitingTool'].includes(state);
    const drafts = new Map();
    let current = '', state = '', timer, generation = 0, busy = false;
    const call = (op, args={}) => request({action:'weviar-ai', op, session:current, ...args});
    function controls() {
        for (const op of ['stop','resume','correct','send','new']) btn(op).disabled = busy;
        list.disabled = input.disabled = busy;
        btn('stop').hidden = !active() && state!=='Paused';
        btn('resume').hidden = state!=='Paused';
        btn('correct').hidden = !active();
        btn('send').textContent = active() ? '追加' : '发送';
        btn('send').disabled = busy || state==='Paused';
    }
    function show(event) {
        const line = document.createElement('div');
        line.className = 'ai-line';
        line.dataset.kind = event.kind;
        const label = document.createElement('b');
        label.textContent = ({user:'你',assistant:'织域 AI',tool:'工具',status:'状态'})[event.kind] || '提示';
        line.append(label,document.createTextNode(event.text));
        log.append(line);
    }
    async function refresh(seq, reset=false) {
        clearTimeout(timer);
        try {
            if (reset) {
                const {sessions} = await call('list');
                if (seq!==generation) return;
                list.replaceChildren(new Option('新会话',''),...sessions.map(s=>new Option(s.title,s.id)));
                list.value=current;
            }
            if (!current) {
                state='';
                log.replaceChildren();
                show({kind:'assistant',text:'可以直接提问。开启节点查询授权后，我还能帮你比较设备状态、查找已登记项目。'});
                hint.textContent='消息与获准查询的数据将发送至节点配置的模型服务。';
                controls();
                return;
            }
            const data = await call('get');
            if (seq!==generation) return;
            const follow = reset || log.scrollHeight-log.scrollTop-log.clientHeight<60;
            state=data.state;
            log.replaceChildren();
            data.events.forEach(show);
            if (data.draft) show({kind:'assistant',text:data.draft});
            if (follow) log.scrollTop=log.scrollHeight;
            hint.textContent = [names[state],data.error].filter(Boolean).join(' · ');
            controls();
            if (active()) timer=setTimeout(()=>refresh(seq),450);
        } catch(e) {
            if (seq!==generation) return;
            hint.textContent=e.message;
            timer=setTimeout(()=>refresh(seq,reset),2500);
        }
    }
    function select(id) {
        drafts.set(current,input.value);
        current=id;
        input.value=drafts.get(id)||'';
        refresh(++generation,true);
    }
    open.onclick=()=>{dialog.showModal();refresh(++generation,true);input.focus()};
    dialog.onclose=()=>{clearTimeout(timer);generation++};
    list.onchange=()=>select(list.value);
    btn('new').onclick=()=>select('');
    btn('close').onclick=()=>dialog.close();
    async function submit(op) {
        if (busy) return;
        const text = ['resume','stop'].includes(op) ? '' : input.value.trim();
        if (!text && !['resume','stop'].includes(op)) return;
        const seq=++generation;
        busy=true;
        controls();
        try {
            const data=await call(op,{text});
            if(seq!==generation) return;
            if(text){drafts.delete(current);input.value=''}
            current=data.id;
            await refresh(seq,true);
        } catch(e) {
            if(seq===generation){
                hint.textContent=e.message;
                if(active()) timer=setTimeout(()=>refresh(seq),2500);
            }
        } finally {busy=false;controls();if(dialog.open)input.focus()}
    }
    for (const op of ['stop','resume','correct']) btn(op).onclick=()=>submit(op);
    btn('send').onclick=()=>submit(active()?'append':'start');
    input.onkeydown=e=>{
        if(e.key==='Enter' && (e.ctrlKey||e.metaKey) && !e.isComposing){
            e.preventDefault();btn('send').click();
        }
    };
};

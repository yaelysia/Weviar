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
            <button data-op="new">新会话</button><button data-op="config">API 设置</button><button data-op="close" aria-label="关闭">×</button></div>
        <div class="ai-profile" aria-live="polite"></div>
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
    let settings=null;
    const call = (op, args={}) => request({action:'weviar-ai', op, session:current, revision:settings?.revision, ...args});
    const activeProfile=()=>settings?.profiles.find(p=>p.id===settings.active);
    function setProfiles(value) {
        settings=value;
        const p=activeProfile();
        const label=p ? [p.name!==p.model?p.name:'',p.model,p.devices?'设备状态':'',p.projects?'项目登记':''].filter(Boolean).join(' · ') : '尚未配置模型';
        el('.ai-profile').textContent=label;
        const summary=document.getElementById('ai-profile-label');
        if(summary)summary.textContent=label;
    }
    function controls() {
        for (const op of ['stop','resume','correct','send','new','config']) btn(op).disabled = busy;
        list.disabled = input.disabled = busy;
        btn('stop').hidden = !active() && state!=='Paused';
        btn('resume').hidden = state!=='Paused';
        btn('correct').hidden = !active();
        btn('send').textContent = active() ? '追加' : '发送';
        btn('send').disabled = busy || state==='Paused' || !activeProfile()?.model;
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
                show({kind:'assistant',text:activeProfile()?.model?'可以直接提问。开启节点查询授权后，我还能帮你比较设备状态、查找已登记项目。':'请先在「API 设置」中选择模型。'});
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
    const configure=aiSettings(request, (next, changed)=>{
        setProfiles(next);
        if(dialog.open){
            if(changed && current)select('');
            else refresh(++generation,true);
        }
    });
    const settingsButton=document.getElementById('ai-configure');
    if(settingsButton)settingsButton.onclick=()=>configure();
    btn('config').onclick=()=>configure();
    open.onclick=async()=>{
        dialog.showModal();
        const seq=++generation;
        btn('send').disabled=true;
        try{
            const next=await call('settings');
            if(seq!==generation)return;
            setProfiles(next);
            await refresh(seq,true);
            if(seq===generation){
                if(!activeProfile()?.model) configure(next);
                else input.focus();
            }
        }catch(e){if(seq===generation)hint.textContent=e.message}
    };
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

// The settings page and chat share one editor. Saved credentials never enter the DOM.
function aiSettings(request, applied) {
    const dialog=document.createElement('dialog');
    dialog.className='ai-config';
    dialog.setAttribute('aria-labelledby','ai-config-title');
    dialog.innerHTML=`<form autocomplete="off">
      <div class="ai-config-head">
        <div><h2 id="ai-config-title">中控 AI · API 设置</h2><p>OpenAI 兼容接口 · 仅在本机保存</p></div>
        <button type="button" data-act="close" aria-label="关闭设置">×</button>
      </div>
      <fieldset>
        <div class="ai-fields">
          <div class="ai-pair">
            <label>选择配置<select name="profileId"></select></label>
            <label>配置名称<input name="label" placeholder="默认使用模型 ID" maxlength="80"></label>
          </div>
          <label>API 地址<input name="url" type="url" required spellcheck="false" maxlength="2048" placeholder="https://api.example.com/v1"></label>
          <p>可填基础地址或完整的 /chat/completions 地址。本机回环地址可使用 HTTP。</p>
          <label>API Key<span class="ai-row"><input name="key" type="password" autocomplete="new-password" spellcheck="false" maxlength="4096">
            <button type="button" data-act="reveal">显示</button></span></label>
          <label class="ai-check"><input type="checkbox" name="clear_key">清除已保存的密钥</label>
          <label>模型 ID<span class="ai-row"><input name="model" required maxlength="256" spellcheck="false" placeholder="输入 ID 或从列表选择">
            <button type="button" data-act="models">获取模型</button></span></label>
          <select name="models" aria-label="可用模型" hidden></select>
          <details>
            <summary>推理强度和上下文</summary>
            <div class="ai-pair ai-params">
              <label>推理强度<select name="effort"><option value="">模型默认</option>
                <option>minimal</option><option>low</option><option>medium</option><option>high</option><option>xhigh</option></select></label>
              <label>上下文窗口<input type="number" required min="4096" max="2000000" name="window"></label>
              <label>最大输出<input type="number" required min="1" name="max_tokens"></label>
            </div>
            <p>单位为 Token。若服务不支持 reasoning_effort，请保留模型默认。</p>
          </details>
          <div class="ai-permissions"><strong>允许模型查询</strong>
            <label class="ai-check"><input type="checkbox" name="devices">设备列表与资源状态</label>
            <label class="ai-check"><input type="checkbox" name="projects">项目登记与目录路径</label>
          </div>
          <p>消息与勾选的查询结果会发送至该服务。正在运行的任务沿用原配置。测试只发送一次模拟工具请求，可能产生费用。</p>
        </div>
      </fieldset>
      <div class="ai-config-foot">
        <p role="status"></p>
        <div class="ai-row">
          <button type="button" data-act="delete">删除配置</button>
          <button type="button" data-act="probe">测试连接</button>
          <button class="primary" type="submit" data-act="save">保存并使用</button>
        </div>
      </div>
    </form>`;
    document.body.append(dialog);
    const form=dialog.querySelector('form');
    const field=name=>form.elements.namedItem(name);
    const button=action=>form.querySelector('[data-act="'+action+'"]');
    const status=form.querySelector('[role=status]');
    const fields=form.querySelector('fieldset');
    let config, ticket=0;
    const binding=data=>{
        const p=data.profiles.find(row=>row.id===data.active);
        return JSON.stringify(p && [p.id,p.url,p.model,p.devices,p.projects]);
    };
    function note(message='',error=false){
        status.textContent=message;
        status.classList.toggle('ai-error',error);
    }
    function lock(value){
        fields.disabled=value;
        for(const key of ['delete','probe','save'])button(key).disabled=value;
    }
    function reveal(value){
        field('key').type=value?'text':'password';
        button('reveal').textContent=value?'隐藏':'显示';
    }
    function dismiss(){
        ticket++;
        field('key').value='';
        reveal(false);
        dialog.close();
    }
    function select(id){
        const p=config.profiles.find(item=>item.id===id) || {window:32768,max_tokens:4096};
        field('profileId').value=id;
        field('label').value=p.name||'';
        for(const k of ['url','model','effort','window','max_tokens'])field(k).value=p[k]??'';
        for(const k of ['devices','projects'])field(k).checked=!!p[k];
        field('models').hidden=true;
        field('key').value='';
        reveal(false);
        field('key').placeholder=p.has_key?(p.env_key?'使用节点密钥文件，留空沿用':'已保存，留空沿用'):'无需鉴权时留空';
        field('clear_key').checked=false;
        field('clear_key').closest('label').hidden=!p.has_key;
        button('delete').hidden=!id;
        note();
    }
    function load(data){
        config=data;
        field('profileId').replaceChildren(
            ...data.profiles.map(p=>new Option(p.name+(p.id===data.active?' · 使用中':''),p.id)),
            new Option('＋ 新增配置',''));
        select(data.active);
        lock(false);
    }
    function profile(){
        return {
            id:field('profileId').value,name:field('label').value.trim(),url:field('url').value.trim(),
            model:field('model').value.trim(),key:field('key').value.trim(),clear_key:field('clear_key').checked,
            devices:field('devices').checked,projects:field('projects').checked,effort:field('effort').value,
            window:field('window').valueAsNumber,max_tokens:field('max_tokens').valueAsNumber
        };
    }
    async function execute(op){
        if(fields.disabled)return;
        const p=profile();
        if(op==='delete'){
            if(!confirm('删除所选 API 配置及其保存的密钥？会话历史仍会保留。'))return;
        }else{
            if(!field('url').reportValidity())return;
            if(op!=='models'){
                if(!field('window').validity.valid||!field('max_tokens').validity.valid)
                    form.querySelector('details').open=true;
                if(!form.reportValidity())return;
            }
        }
        const seq=++ticket;
        lock(true);
        note(({models:'正在获取模型…',probe:'正在测试流式响应与工具调用…',save:'正在保存…',delete:'正在删除…'})[op]);
        try{
            const data=await request({action:'weviar-ai',op,revision:config.revision,
                ...(op==='delete'?{id:p.id}:{profile:p})});
            if(seq!==ticket)return;
            if(op==='models'){
                field('models').replaceChildren(new Option('选择模型（'+data.models.length+'）',''),
                    ...data.models.map(id=>new Option(id,id)));
                field('models').hidden=false;
                if(data.models.length===1&&!p.model)field('model').value=data.models[0];
                field('models').value=data.models.includes(field('model').value)?field('model').value:'';
                note('已获取 '+data.models.length+' 个模型。');
            }else if(op==='probe'){
                note(data.tools?'连接成功，流式响应和工具调用均已验证。':'流式响应正常，模型未返回测试工具调用。');
            }else{
                const changed=binding(data)!==binding(config);
                applied(data,changed);
                if(op==='delete'){load(data);note('配置已删除。')}
                else dismiss();
            }
        }catch(e){if(seq===ticket)note(e.message,true)}
        finally{if(seq===ticket)lock(false)}
    }
    form.noValidate=true;
    form.onsubmit=e=>{e.preventDefault();execute('save')};
    form.oninput=()=>note();
    field('profileId').onchange=()=>select(field('profileId').value);
    field('models').onchange=()=>{if(field('models').value)field('model').value=field('models').value};
    field('url').oninput=()=>field('models').hidden=true;
    field('key').oninput=()=>{field('clear_key').checked=false;field('models').hidden=true};
    field('clear_key').onchange=()=>{if(field('clear_key').checked)field('key').value='';field('models').hidden=true};
    button('reveal').onclick=()=>reveal(field('key').type==='password');
    button('close').onclick=dismiss;
    for(const op of ['models','probe','delete'])button(op).onclick=()=>execute(op);
    dialog.oncancel=e=>{e.preventDefault();dismiss()};
    return async initial=>{
        const seq=++ticket;
        lock(true);
        note('正在加载配置…');
        dialog.showModal();
        try{
            const data=initial||await request({action:'weviar-ai',op:'settings'});
            if(seq!==ticket)return;
            load(data);
            fields.scrollTop=0;
            if(!data.active)field('url').focus();
        }catch(e){if(seq===ticket)note(e.message,true)}
    };
}

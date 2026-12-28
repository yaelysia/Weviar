'use strict';

// 维护和设置面板。目标、草稿和进行中的操作都由它自己保存，主控台的普通刷新
// 不会替换没保存的内容，也不会让进行中的操作换到别的设备。
const nodeManagement = (() => {
    const $m = id => document.getElementById('management-' + id);
    let target, label, page, generation = 0, pending = false, processQuery = '', monitorTimer;
    let batchRows = [], batchCatalog, snapshotTimer, snapshotRead = 0, confirming = false;
    let batchProvider='direct', singleProvider='direct', singleCatalog=null;
    const retained = new Map();
    // 只复用读取结果。控件每次按当前的操作代次重建，旧控件不会再执行操作。
    let pageReads, readingPage=false;
    const positions=new Map();
    // 面板只有一个，挂在设备页签或批量更新里。收起后 open 为假，迟到的结果一律丢弃。
    const dialog = {open: false, place: ''};
    const groups = {
        care: [['processes','进程'],['logs','日志'],['network','网络'],['environment','环境'],['power','电源']],
        settings: [['node','基本'],['agents','Agent'],['tools','外部工具'],['config','连接']]
    };
    let group = 'care';
    let routeToken = 0;
    const routePaths = ['direct','relay','member','proxy'];
    const routeNames = {direct:'直连（系统路径，可能受 TUN 影响）',relay:'公共中继',member:'成员中继',proxy:'代理中继',public_proxy:'代理直达'};
    const routeModes = [['auto','自动'],['direct','优先直连'],['proxy','优先代理'],['only','仅代理']];
    const routeModeNames = Object.fromEntries(routeModes);
    const routeModeHints = {
        auto:'自动选择可用线路，失败时尝试其他线路。',
        direct:'优先直连。失败时尝试已配置的代理和其他线路。',
        proxy:'优先经代理，不可用时改用其他线路。',
        only:'只经代理，不可用时不会改用其他线路。'
    };
    const scroller = () => $m('body').closest?.('.main, dialog') || $m('body').parentElement || {};
    function resetViews(){
        positions.clear();
        retained.clear();
        pageReads?.clear();
    }
    function rememberView(){
        const body=$m('body');
        if(!body.childElementCount || pending || body.firstElementChild?.inert)return;
        // Registry forms belong to the revision read for this page. A new read
        // should not restore stale edited metadata onto another revision.
        if(page==='tools'){positions.delete(page);return;}
        const fields=new Map();
        for(const input of body.querySelectorAll('input[aria-label]:not([type=password])')){
            if(input.value!==input.defaultValue)
                fields.set(input.getAttribute('aria-label'),input.value);
        }
        // 过期内容重新读取时先原样显示。绑在旧代次上的控件不能再点。
        const preview=page==='processes'||page==='environment'?
            []:[...body.children];
        positions.set(page,{top:scroller().scrollTop,fields,preview});
    }
    function restoreView(saved){
        if(!saved)return;
        for(const input of $m('body').querySelectorAll('input[aria-label]:not([type=password])')){
            const value=saved.fields.get(input.getAttribute('aria-label'));
            if(value!==undefined)input.value=value;
        }
        scroller().scrollTop=saved.top;
    }
    let taskReads;
    function clearTasks() { taskReads?.clear(); }
    const batchSelected = new Set(), batchStatus = new Map();
    function setPending(value,reading=false) {
        pending = value;
        readingPage=value && reading;
        $m('body').inert = value;
        $m('refresh').disabled = value;
        $m('body').setAttribute('aria-busy', String(value));
        // 写入没结束前不换分类，读取时可以随时切走。
        for (const item of $m('tabs').children) item.setAttribute('aria-disabled', String(value && !reading));
    }
    function message(value) { $m('message').textContent = value || ''; $m('message').hidden = !value; }
    // bare 用在标题已经写明用途的行里，只留读屏名称。
    function field(name, value, type='text', bare=false) {
        const input = create('input'); input.type = type; input.defaultValue = value ?? '';
        input.setAttribute('aria-label', name); return el('label','management-field',bare?null:name,input);
    }
    // 会中断工作的操作先确认，soft 表示能恢复，确认按钮不标红。
    function control(name, fn, {impact = '', title = name, ask = '', soft = false, kind = ''} = {}) {
        const item = btn(name, async () => {
            if (pending || confirming) return;
            if (impact) {
                const ticket = generation;
                let accepted;
                confirming = true;
                try {
                    accepted = await window.WeviarUI.confirm({title, description: ask || '在 ' + label + ' 上' + title + '？',
                        impact, confirmLabel: title, soft});
                } finally {
                    if (ticket === generation) confirming = false;
                }
                if (!accepted || ticket !== generation || !dialog.open || pending || !item.isConnected || item.disabled) return;
            }
            return fn();
        }, kind);
        return item;
    }
    function row(name, detail, ...controls) {
        return el('div','row',el('div','grow',name,detail?create('p',detail):null),...controls);
    }
    function bindTarget(id) {
        if (id === 'local') return {id};
        return {id, connection: findPeer(id)?.connection || storageSource(id)?.connection};
    }
    function call(op, params={}) {
        return callTarget(target,op,params);
    }
    async function callTarget({id,connection}, op, params={}) {
        if (id !== 'local' && !connection) throw Error('还没有连上这台设备，请检查连接后再试。');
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
            if (id && result.id!==id) throw Error('读到的任务编号对不上，请刷新后再看。');
            return result;
        },5000,force);
    }
    function refreshDevice(device) {
        if (device.id === 'local') return load();
        if (bindTarget(device.id).connection === device.connection)
            return perform({action:'check', endpoint:device.id});
    }
    const jobNames = {queued:'排队中',running:'处理中',waiting_input:'等你确认',unknown:'待核对',cancelled:'已停止',complete:'已完成',error:'失败',
        checking:'正在检查',downloading:'正在下载',transferring:'正在发送安装包',verifying:'正在校验安装包',installing:'正在安装',switching:'正在切换到新版本',
        available:'有新版本',up_to_date:'已是最新版本',no_release:'还没有正式版本'};
    const jobText = job => job?.phase === 'idle' ? '' : jobNames[job?.phase] || job?.phase || '';
    const jobTone = phase => ({running:'busy',checking:'busy',downloading:'busy',transferring:'busy',verifying:'busy',installing:'busy',switching:'busy',waiting_input:'warn',unknown:'warn',error:'error'})[phase] || 'none';
    const sentence = (...parts) => parts.filter(Boolean).map(part => String(part).replace(/[。.]$/, '')).join('。') + (parts.some(Boolean) ? '。' : '');
    // 选择代下载后只让来源访问发行站点。目标需要自己下载时由用户明确选择。
    function supportsUpdate(id, cap) {
        const remote=findPeer(id);
        const peer=id==='local'?snapshot?.local:(remote?.result?.node||remote?.last_node);
        return !!peer?.capabilities?.includes(cap);
    }
    function providerChoices(exclude) {
        const rows=[{id:'direct',name:'由设备自己下载'}];
        if(exclude!=='local'&&supportsUpdate('local','node.update-provider.v1'))
            rows.push({id:'local',name:'由本机下载后发送'});
        for(const p of snapshot?.peers||[]) {
            if(p.endpoint!==exclude&&supportsUpdate(p.endpoint,'node.update-provider.v1')&&bindTarget(p.endpoint).connection)
                rows.push({id:p.endpoint,name:'由 '+peerName(p)+' 下载后发送'});
        }
        return rows;
    }
    function providerSelect(choice,exclude,change) {
        const select=create('select','','input');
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
            throw Error('选中的来源设备还不支持下载实验版。');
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
        const label=field('实验版的版本号',value?.includes('-alpha.')?value:'','text',true);
        label.querySelector('input').placeholder='0.9.7-alpha.1';
        return label;
    }
    function readAlpha(label) {
        const version=label.querySelector('input').value.trim().replace(/^v/,'');
        if(/^(?:0|[1-9]\d{0,5})\.(?:0|[1-9]\d{0,5})\.(?:0|[1-9]\d{0,5})-alpha\.[1-9]\d{0,5}$/.test(version))return version;
        message('请填完整的实验版版本号，例如 0.9.7-alpha.1。');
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
        progress(sentence('等待来源设备确认',uncertain));
        // A slow relay can take longer than the observation window. Extend
        // it on real progress only, not on repeated or missing receipts.
        let deadline=Date.now()+720000, lastProgress='';
        let missing=0;
        while(current()&&Date.now()<deadline){
            try{
                const job=provider==='local'?await api({action:'update-distribution-status',request_id:id}):
                    await callTarget(source,'update-provider-status',{request_id:id});
                missing=0;
                const observed=JSON.stringify([job.phase,job.attempt,job.transferred]);
                if(observed!==lastProgress){
                    lastProgress=observed;
                    deadline=Date.now()+720000;
                }
                progress(sentence(jobText(job),job.message));
                if(job.phase==='complete')return {complete:true};
                if(job.phase==='error')return {error:job.message||'没有把安装包发送过去'};
                if(job.phase==='unknown')return {unknown:true,error:sentence(job.message||'还不确定有没有装好','原任务 '+id)};
            }catch(e){
                // 响应丢失后只查询来源设备上的原任务，不重新提交。
                progress(sentence('暂时不确定进度，正在查询原任务',e.message));
                if(device.id==='local'){
                    await load().catch(()=>{});
                    const currentSource=bindTarget(provider);
                    if(currentSource.connection)source=currentSource;
                }
                if(uncertain&&++missing>=3)return {unknown:true,error:sentence(uncertain,'请核对原任务 '+id)};
            }
            await new Promise(resolve=>setTimeout(resolve,2000));
        }
        return {unknown:true,error:sentence('还不确定有没有装好','原任务 '+id)};
    }
    async function checkSingleProvider(ticket, version) {
        singleCatalog=null;
        if(singleProvider==='direct'&&!version){
            await action('update-check',{},false);
            if(ticket===generation)await draw(ticket);
            return;
        }
        setPending(true);message('正在读取可用版本…');
        try{
            const catalog=await providerCatalog(singleProvider,version);
            if(ticket!==generation)return;
            singleCatalog=catalog;
            message(catalog.latest?(version?'找到实验版 ':'最新的正式版本是 ')+catalog.latest+'。':'还没有正式版本。');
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
            message(result.complete?'已更新到 '+version+'。':result.error);
            if(result.complete){
                singleCatalog=null;
                // 原任务确认新版本已经运行后才重新绑定，身份由后端核验。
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
                message(sentence(jobText(s.update),s.update?.message));
                if(!s.updating&&!['checking','downloading','switching','idle'].includes(s.update?.phase)){
                    if(page==='node')await draw(ticket);
                    if(ticket===generation && (op==='restart'||op==='update-install'))await refreshDevice(watched);
                    return;
                }
            }catch(e){if(ticket===generation)message('这台设备暂时没有回应，正在重新读取状态。');}
            finally{if(ticket===generation)setPending(false);}
            if(ticket===generation){
                if(Date.now()<deadline)monitorTimer=setTimeout(tick,3000);
                else message('还不确定最后的结果，请刷新后再看。');
            }
        };
        monitorTimer=setTimeout(tick,3000);
    }
    async function action(op, params={}, refresh=true) {
        if (pending) return;
        const ticket=generation, device=target;
        setPending(true); message('正在等待 '+label+' 回应…');
        try {
            const value=await call(op,params);
            if(ticket!==generation)return;
            pageReads?.clear();
            message(sentence(value?.message || label + ' 已收到'));
            if (value?.command) $m('message').append(create('code', value.command, 'code'));
            if(['update-check','update-install','restart'].includes(op))watch(op);
            if(refresh) await draw(ticket);
            if(ticket===generation && ['rename','resources'].includes(op))await refreshDevice(device);
            return value;
        } catch(e) { if(ticket===generation)message(e.message); }
        finally { if(ticket===generation)setPending(false); }
    }
    function nav() {
        const inline = dialog.place === 'device';
        $m('head').hidden = inline;
        $m('tabs').hidden = !inline;
        $m('tabs').replaceChildren(...(inline ? groups[group] : []).map(([key, name]) => {
            const item = link('#/devices/' + target.id + '/' + group + '/' + key, '', name);
            item.dataset.key = key;
            setCurrent(item, key === page);
            return item;
        }));
    }
    function turn(key, next = group) {
        if (confirming || (pending && !readingPage)) return;
        rememberView();
        generation++;
        clearTimeout(monitorTimer);
        clearTimeout(snapshotTimer);
        setPending(false);
        page = key;
        group = next;
        $m('body').replaceChildren();
        nav();
        refresh(true);
    }
    async function refresh(returning=false) {
        if(pending)return;
        if(page==='batch'){await runBatch('status');return;}
        const ticket=generation, saved=returning ? positions.get(page) : null;
        setPending(true,true);
        if(saved?.preview.length){
            for(const element of saved.preview)element.inert=true;
            $m('body').replaceChildren(...saved.preview);
            scroller().scrollTop=saved.top;
            message('正在更新，先显示上次的内容。');
        }else message('正在读取…');
        try {
            const warning=await draw(ticket,returning);
            if(ticket===generation){message(warning);restoreView(saved);}
        }
        catch(e){if(ticket===generation)message((saved?.preview.length?'没有更新成功，下面是上次的内容。':'')+e.message);}
        finally{if(ticket===generation)setPending(false);}
    }
    // 安装和更新进行中时只重画这几行，直到有结果。
    function monitorAgents(ticket,panel,agents,readInfo) {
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
                const data=await readInfo();
                if(!current() || read!==revision)return;
                if(pending || confirming)return schedule();
                const results=[];
                for(const old of agents.filter(busy)) {
                    const next=data.agents.find(a=>a.id===old.id);
                    const job=next?.job, name=old.id==='claude-code'?'Claude Code':'Codex';
                    if(!job || (old.job.id && old.job.id!==job.id)) {
                        results.push(name+' 的任务记录变了，请核对现在的版本');
                    } else if(!busy(next)) {
                        const version=job.version||next.version;
                        results.push(sentence(name+(job.phase==='complete'?' 的'+operation(job)+'已完成'+(version?'，现在是 '+version:''):' 的'+operation(job)+'没有成功'),job.phase==='complete'?'':job.message));
                    }
                }
                agents=data.agents;
                render(results);
            } catch(e) {
                if(!current() || read!==revision)return;
                if(!pending)message('暂时读不到安装进度，会自动再查。'+e.message);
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
            return job.action==='install-sdk'?' SDK 安装':job.action==='install'?'安装':'更新';
        }
        function render(results=[]) {
            const rows=[], progress=[];
            for(const a of agents) {
                const cc=a.id==='claude-code', name=cc?'Claude Code':'Codex';
                const job=a.job, sdk=job?.action==='install-sdk';
                const elapsed=job?.created?Math.max(0,Math.floor(Date.now()/1000-job.created)):0;
                if(busy(a))progress.push(name+' 正在'+operation(job).trim()+'，已用 '+elapsed+' 秒');
                const cli=control(busy(a)&&!sdk?'正在处理…':a.installed?'更新':'安装',()=>start(a,a.installed?'update':'install'),
                    {title:(a.installed?'更新 ':'安装 ')+name,soft:true,impact:'会改动 '+label+' 上运行账户的 '+name+'，不会自动登录。正在使用的会话会在空闲后切换到新版本。'});
                cli.disabled=busy(a);
                const diagnostic=cc && (a.diagnostic || (target.id==='local' && !a.ready &&
                    !snapshot.claude_discovery?.ready && snapshot.claude_discovery));
                const reason=diagnostic && (!a.ready || diagnostic.checking) ? [diagnostic.label,diagnostic.message] : [];
                const version=a.installed?String(a.version||job?.version||'版本未知').replace(/^\D+(?=\d)|\s*\(.*\)$/g,''):'';
                const failed=job?.phase==='error'?['上次'+operation(job)+'没有成功',job.message]:[];
                const skill=control(a.skill?'重新安装 Skill':'安装 Skill',()=>action('agent-install',{agent:a.id}),{kind:'plain'});
                skill.title='让 '+name+' 知道怎样使用织域'+(cc?'，同时接入织域的 MCP':'');
                rows.push(row(name,sentence(a.installed?version:'',...reason,...failed,
                    a.installed&&!a.skill?'还没有接入织域':''),WeviarUI.state(!a.installed?'没有安装':a.ready?'可以使用':'还不能用',a.ready?'good':a.installed?'warn':'none'),skill,cli));
                if(cc && a.installed && a.sdk) {
                    const installing=sdk&&busy(a);
                    const install=control('下载并安装',()=>start(a,'install-sdk'),{title:'安装 Claude Agent SDK',soft:true,
                        impact:'从 PyPI 下载，装到织域专用的目录，不改动已有的 Claude Code 和 Python。'});
                    install.disabled=busy(a);
                    if(installing || !a.sdk.ready)rows.push(row('Claude Agent SDK',installing?'正在下载和验证，请稍候。':a.sdk.installable?
                        '没有安装。不影响使用，只是读不到织域以外的历史会话。':'暂时不能用，请检查协作台使用的 Python 和 SDK 目录。',
                        ...(!installing&&a.sdk.installable?[install]:[])));
                }
            }
            panel.replaceChildren(...rows);
            if(progress.length) {
                schedule();
                results.push(...progress);
            } else if(agents.some(a=>a.diagnostic?.checking))schedule();
            if(panel.isConnected)message(sentence(...results));
        }
        render();
        return async()=>{
            if(await action('agent-refresh',{},false) && current()){
                revision++;
                schedule(0);
            }
        };
    }
    function routePayload(device, action, extra) {
        const payload = {action, endpoint:device.id};
        if (device.id !== 'local' && device.connection) payload.connection = device.connection;
        return Object.assign(payload, extra);
    }
    const routeSettings = (device, extra) => api(routePayload(device, 'route-settings', extra));
    const routeProbe = (device, path) => api(routePayload(device, 'route-probe', {path}));
    function routeWhen(at) {
        if (!Number.isFinite(at) || at <= 0) return null;
        const ms = at * 1000;
        return {text:WeviarUI.when(ms),full:WeviarUI.stamp(ms)};
    }
    function routeDetail(result, withPath = true) {
        if (!result || typeof result !== 'object') return '';
        const parts = [];
        if (withPath) parts.push(routeNames[result.path] || '未知线路');
        if (Number.isFinite(result.handshake_ms) && result.handshake_ms < result.ms) {
            parts.push('选路共用 ' + Math.round(result.ms) + ' ms，所用线路握手 ' + Math.round(result.handshake_ms) + ' ms');
        } else parts.push(Number.isFinite(result.ms) ? '耗时 ' + Math.round(result.ms) + ' ms' : '耗时未知');
        if (result.reused === true) parts.push('复用已有连接');
        else if (result.reused === false) parts.push('未复用，新建连接');
        if (result.reason != null && String(result.reason).trim()) parts.push('回退原因：' + String(result.reason).trim());
        const when = routeWhen(result.at);
        if (when) parts.push(WeviarUI.glue('记录于', when.text));
        return sentence(...parts);
    }
    function routePanel(device, ticket) {
        const token = ++routeToken;
        const alive = () => dialog.open && ticket === generation && token === routeToken;
        if (device.id === 'local') {
            const input = create('input', '', 'input');
            input.type = 'text';
            input.placeholder = 'http://127.0.0.1:7890';
            input.setAttribute('aria-label', 'HTTP(S) 出口');
            const save = btn('保存出口', () => saveProxy());
            const status = create('p', 'sub');
            status.setAttribute('role', 'status');
            status.textContent = '正在读取线路设置…';
            const section = el('section', '',
                row('本机代理', '代理直达使用本机 HTTP 代理，代理中继还支持 HTTPS。留空移除代理。', input, save),
                status);
            let proxy = '', dirty = false, saving = false, savedOnce = false, loaded = false, requestSeq = 0;
            input.addEventListener('input', () => { dirty = true; });
            const busy = value => { input.disabled = value; save.disabled = value; };
            busy(true);
            routeSettings(device).then(data => {
                if (!alive() || savedOnce) return;
                proxy = typeof data?.proxy === 'string' ? data.proxy : '';
                input.defaultValue = proxy;
                const draft = positions.get(page)?.fields?.get('HTTP(S) 出口');
                if (!saving && !dirty) input.value = draft !== undefined ? draft : proxy;
                if (!saving) { loaded = true; busy(false); status.textContent = ''; }
            }, error => {
                if (!alive() || savedOnce) return;
                if (!saving) status.textContent = '读不到线路设置：' + error.message;
            });
            async function saveProxy() {
                if (!loaded || saving) return;
                saving = true;
                const request = ++requestSeq;
                busy(true);
                status.textContent = '正在保存出口…';
                const value = input.value.trim();
                try {
                    const data = await routeSettings(device, {save:true,proxy:value});
                    if (!alive() || request !== requestSeq) return;
                    const saved = data && typeof data.proxy === 'string' ? data.proxy : value;
                    proxy = saved;
                    savedOnce = true;
                    input.defaultValue = saved;
                    input.value = saved;
                    dirty = false;
                    positions.get(page)?.fields?.delete('HTTP(S) 出口');
                    status.textContent = saved ? '已保存出口。' : '已清除出口。';
                } catch (error) {
                    if (!alive() || request !== requestSeq) return;
                    status.textContent = '没有保存出口：' + error.message;
                } finally {
                    if (alive() && request === requestSeq) {
                        saving = false;
                        busy(false);
                    }
                }
            }
            return section;
        }
        const modeHint = create('p','正在读取线路设置…');
        const seg = el('div','seg');
        seg.setAttribute('role','group');
        seg.setAttribute('aria-label','线路策略');
        const modeButtons = new Map();
        for (const [mode, name] of routeModes) {
            const item = button(name, () => chooseMode(mode));
            item.setAttribute('aria-pressed', 'false');
            item.disabled = true;
            modeButtons.set(mode, item);
            seg.append(item);
        }
        const lastDetail = create('p','正在读取最近实际线路…');
        const lastRow = el('div','row',el('div','grow',create('span','最近实际线路'),lastDetail));
        const pub = {ssh:'',port:null,manual:false};
        const pubInput = create('input','','input');
        pubInput.type = 'text'; pubInput.placeholder = '203.0.113.8:443'; pubInput.setAttribute('aria-label','公网 SSH 地址');
        const pubSave = btn('保存公网地址', () => savePublic()), pubClear = btn('清空', () => savePublic(''));
        const gwInput = create('input','','input');
        gwInput.type = 'number'; gwInput.min = '1024'; gwInput.max = '65535'; gwInput.placeholder = '例如 38000';
        gwInput.setAttribute('aria-label','织域网关回环端口');
        const fold = el('details','fold',create('summary','旧版设备可手填织域网关端口'),
            row('织域网关回环端口','填写目标设备上织域网关的本地端口，随公网地址一起保存。无需对公网开放。',gwInput));
        const pubNote = create('p','选填目标的公网 IPv4 和 SSH 端口。保存后选择「优先代理」或「仅代理」即可通过本机 HTTP 代理直达。');
        const pubRow = el('div','row',el('div','grow',create('span','公网 SSH 地址'),pubNote),pubInput,pubSave,pubClear);
        const probeButton = btn('对比线路', () => startProbes());
        const probeNote = create('p','并行测量各条线路的成员认证耗时，包含未使用代理的线路。测试不会更改连接策略。');
        const probeHead = el('div','row',el('div','grow',create('span','对比测试线路'),probeNote),probeButton);
        const probeRows = new Map(), probeList = el('div');
        const addProbe = path => {
            const stateNode = WeviarUI.state('未测试');
            const detailNode = create('p','还没有测试。','sub');
            probeList.append(el('div','row',el('div','grow',create('span',routeNames[path]),detailNode),stateNode));
            probeRows.set(path,{state:stateNode,detail:detailNode});
        };
        const status = create('p','sub');
        status.setAttribute('role','status');
        status.textContent = '正在读取线路设置…';
        for (const path of routePaths) addProbe(path);
        const section = el('section','',
            create('h3','连接线路'),
            el('div','row',el('div','grow',create('span','线路策略'),modeHint),seg),
            lastRow,
            pubRow,
            fold,
            probeHead,
            probeList,
            status);
        let modeState = '', saving = false, savedOnce = false, loaded = false, requestSeq = 0, pubSaving = false, pubSeq = 0, probing = false, probeSeq = 0;
        const PUB = '公网 SSH 地址', GW = '织域网关回环端口', numOrNull = v => Number.isInteger(v) && v >= 1 && v <= 65535 ? v : null;
        const dropDrafts = () => { for (const k of [PUB, GW]) positions.get(page)?.fields?.delete(k); };
        function applyLast(last) {
            const value = last && typeof last === 'object' ? last : null;
            lastDetail.textContent = value ? routeDetail(value) : '还没有实际线路记录。';
            lastDetail.title = value ? routeWhen(value.at)?.full || '' : '';
        }
        function applyPub(data) {
            if (typeof data?.public_ssh === 'string') pub.ssh = data.public_ssh;
            if (Object.hasOwn(data || {},'gateway_port')) pub.port = numOrNull(data.gateway_port);
            pub.manual = data?.gateway_manual === true;
            pubInput.defaultValue = pub.ssh;
            gwInput.defaultValue = pub.port == null ? '' : String(pub.port);
            for (const [input,key] of [[pubInput,PUB],[gwInput,GW]]) {
                input.value = positions.get(page)?.fields?.get(key) ?? input.defaultValue;
            }
        }
        function lock() {
            const busy = pubSaving || saving;
            for (const item of [pubSave, pubClear]) item.disabled = busy || !loaded || probing;
            pubInput.disabled = gwInput.disabled = busy || !loaded;
            probeButton.disabled = probing || busy || !loaded;
            for (const item of modeButtons.values()) item.disabled = busy || !loaded;
        }
        function showMode() {
            const proxyMode = modeState === 'proxy' || modeState === 'only';
            const hint = modeState ? routeModeHints[modeState] : '选择连接这台设备时优先使用的线路。';
            modeHint.textContent = hint + (proxyMode && pub.ssh ? '代理直达公网 SSH，仍需通过织域成员认证。' : '');
        }
        function syncPub() {
            showMode();
            fold.hidden = pub.port != null && !pub.manual;
            fold.open = pub.manual;
            if (pub.ssh && !probeRows.has('public_proxy')) addProbe('public_proxy');
            if (!pub.ssh && probeRows.size > routePaths.length) { probeList.lastElementChild.remove(); probeRows.delete('public_proxy'); }
            lock();
        }
        function applyMode(mode) {
            modeState = typeof mode === 'string' && Object.hasOwn(routeModeNames, mode) ? mode : '';
            for (const [key, item] of modeButtons) item.setAttribute('aria-pressed', String(key === modeState));
        }
        lock();
        routeSettings(device).then(data => {
            if (!alive() || savedOnce) return;
            loaded = true;
            applyLast(data?.last);
            applyMode(data?.mode);
            applyPub(data);
            syncPub();
            if (!saving && !pubSaving) status.textContent = '';
        }, error => {
            if (!alive() || savedOnce) return;
            lastDetail.textContent = '读不到最近实际线路。';
            lastDetail.title = '';
            if (!saving && !pubSaving) status.textContent = '读不到线路设置：' + error.message;
        });
        async function chooseMode(mode) {
            if (!loaded || saving || pubSaving || !Object.hasOwn(routeModeNames,mode) || mode === modeState) return;
            saving = true;
            const request = ++requestSeq;
            lock();
            status.textContent = '正在保存线路策略…';
            try {
                const data = await routeSettings(device,{save:true,mode});
                if (!alive() || request !== requestSeq) return;
                savedOnce = true;
                applyMode(data && Object.hasOwn(routeModeNames,data.mode) ? data.mode : mode);
                if (data && Object.hasOwn(data,'last')) applyLast(data.last);
                showMode();
                status.textContent = '已保存线路策略。';
            } catch (error) {
                if (!alive() || request !== requestSeq) return;
                status.textContent = '没有保存线路策略：' + error.message;
                if (!loaded) lastDetail.textContent = '还没有读取最近实际线路。';
            } finally {
                if (alive() && request === requestSeq) {
                    saving = false;
                    lock();
                }
            }
        }
        async function savePublic(clear) {
            if (!loaded || pubSaving || saving || probing) return;
            const value = clear !== undefined ? clear : pubInput.value.trim();
            const needGW = Boolean(value) && !fold.hidden;
            const gateway = needGW ? numOrNull(gwInput.valueAsNumber) : null;
            if (needGW && (gateway == null || gateway < 1024)) {
                fold.open = true;
                status.textContent = '请填写目标设备的网关回环端口（1024–65535）。';
                return;
            }
            pubSaving = true;
            const request = ++pubSeq;
            lock();
            status.textContent = value ? '正在保存公网地址…' : '正在清空公网地址…';
            try {
                const data = await routeSettings(device,{save:true,public_ssh:value,gateway_port:gateway});
                if (!alive() || request !== pubSeq) return;
                savedOnce = true;
                dropDrafts();
                applyPub(data && typeof data.public_ssh === 'string' ? data : {public_ssh:value, gateway_port:gateway, gateway_manual:gateway != null});
                syncPub();
                status.textContent = pub.ssh ? '已保存公网 SSH 地址。' : '已清除公网 SSH 地址。';
            } catch (error) {
                if (!alive() || request !== pubSeq) return;
                status.textContent = '没有保存公网 SSH 地址：' + error.message;
            } finally {
                if (alive() && request === pubSeq) {
                    pubSaving = false;
                    lock();
                }
            }
        }
        function setProbe(path, label, tone, detail, title = '') {
            const entry = probeRows.get(path);
            entry.state.textContent = label;
            entry.state.dataset.tone = tone;
            entry.detail.textContent = detail;
            entry.detail.title = title;
        }
        function startProbes() {
            if (!loaded || probing || pubSaving || saving) return;
            probing = true;
            const round = ++probeSeq;
            const paths = [...probeRows.keys()];
            const remaining = {n: paths.length};
            lock();
            const finish = () => {
                if (!alive() || round !== probeSeq) return;
                if (--remaining.n === 0) {
                    probing = false;
                    lock();
                }
            };
            for (const path of paths) {
                setProbe(path,'测试中','busy','正在测试成员认证握手…');
                let pending;
                try { pending = routeProbe(device,path); }
                catch (error) { pending = Promise.reject(error); }
                pending.then(result => {
                    if (!alive() || round !== probeSeq) return;
                    setProbe(path,'可用','good',routeDetail(result,false) || '已完成。',routeWhen(result?.at)?.full || '');
                    finish();
                }, error => {
                    if (!alive() || round !== probeSeq) return;
                    setProbe(path,'失败','error','测试失败：' + (error?.message || '未知错误'));
                    finish();
                });
            }
        }
        return section;
    }
    async function draw(ticket,reuse=false) {
        const body=$m('body');
        const device=target;
        const read=(op,params={},force=!reuse)=>{
            pageReads??=agentReadCache();
            const key=JSON.stringify([device.id,device.connection,op,params]);
            return pageReads.read(key,()=>callTarget(device,op,params),op==='agent-info'?5000:12000,force);
        };
        if(page==='batch'){drawBatch();return;}
        if(page==='node') {
            const s=await read('status');if(ticket!==generation)return;
            label=s.name||label;
            const name=field('设备名称',s.custom_name||s.name,'text',true);
            const update=s.update||{};
            const blocked=s.copying?'正在复制文件，结束后才能更新或重启':s.updating?'正在进行另一项更新或重启':s.busy?'正在更新接入':'';
            const restart=control('重启织域',()=>action('restart',{},false),{title:'重启织域服务',soft:true,impact:'连接会中断几秒。持久终端里的程序继续运行。'});
            const choices=providerChoices(target.id);
            if(!choices.some(p=>p.id===singleProvider)||!supportsUpdate(target.id,'node.update-staged.v1')&&singleProvider!=='direct'){
                singleProvider='direct';singleCatalog=null;
            }
            const member=usesProvider(target,s,singleProvider);
            const alpha=singleCatalog?.latest?.includes('-alpha.');
            const next=member||alpha?selectedVersion(singleCatalog,s):(update.phase==='available'?update.latest:null);
            const install=control('安装 '+next,()=>member?installSingleProvider(target,next,singleProvider):action('update-install',{version:next},false),
                {title:'安装 '+next,soft:true,kind:'primary',impact:(alpha?'这是实验版。':'')+'会重启那台设备的织域服务，连接会中断一会儿。持久终端里的程序继续运行。'});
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
            const sampled=s.resources?.sampled_at;
            const rows=[
                row('设备名称','其他设备也会看到这个名称。',name,control('保存名称',()=>action('rename',{name:name.querySelector('input').value}))),
                row('织域 '+s.version,member&&!s.updating?
                    (singleCatalog?.latest?'下载设备查到的版本是 '+singleCatalog.latest:'由选中的设备检查并下载安装包'):
                    sentence(jobText(update),update.message),sourcePicker,check,next&&!alpha?install:null),
                row('织域服务',blocked?blocked+'。':s.running?'正在运行，其他设备可以连接。':'正在运行，但没有启用接入，其他设备连不上它。',restart),
                row('资源数据',sampled?WeviarUI.updated(sampled*1000)+'。':'还没有数据。',control('重新读取',()=>action('resources',{},false)))
            ];
            if(s.capabilities?.includes('node.update-alpha.v1')) {
                const fold=el('details','fold',create('summary','实验版更新'),row('按版本号检查','实验版用来提前试用，可能不稳定。',alphaInput,alphaCheck,next&&alpha?install:null));
                fold.open=Boolean(alpha);
                rows.push(fold);
            }
            for(const job of s.distributions||[]){
                const receiver=job.recipient?.device;
                rows.push(row('把 '+job.version+' 发送给 '+(receiver?sharedDevice(receiver)?.name||receiver.slice(0,8):'其他设备'),sentence(job.message,job.phase==='unknown'?'原任务 '+job.request_id:''),
                    WeviarUI.state(jobText(job),jobTone(job.phase)),
                    ...(job.phase==='unknown'?[control('核对结果',async()=>{
                        try{
                            const confirmed=await call('update-provider-status',{request_id:job.request_id});
                            if(ticket===generation){message(sentence(jobText(confirmed),confirmed.message));await draw(ticket);}
                        }catch(error){if(ticket===generation)message(error.message);}
                    })]:[])));
            }
            body.replaceChildren(...rows);
        } else if(page==='agents') {
            const data=await read('agent-info');if(ticket!==generation)return;
            const agentPanel=el('div');
            const recheck=monitorAgents(ticket,agentPanel,data.agents,()=>read('agent-info',{},true));
            body.replaceChildren(agentPanel,el('div','line manage-foot',control('重新检测',recheck)));
        } else if(page==='tools') {
            if(!supportsUpdate(device.id,'node.external-tools.v1')){
                body.replaceChildren(create('p','目标节点尚不支持外部工具登记，请更新并重新探测。','sub'));return;
            }
            const data=await read('external-tools-list',{query:'',cursor:0,limit:64});
            if(ticket!==generation)return;
            const entries=data.tools||[], states={unknown:'未确认',available:'可用（手动确认）',unavailable:'不可用（手动确认）'};
            function editor(entry){
                const tool=entry?.tool||{};
                const labels={id:'工具 ID',name:'名称',description:'用途',invocation:'调用说明',version:'版本（可选）',skill:'Skill 位置（可选）'};
                const fields=Object.fromEntries(Object.entries(labels).map(([key,name])=>[key,field(name,tool[key]||'')]));
                for(const [key,wrapper] of Object.entries(fields))wrapper.querySelector('input').setAttribute('aria-label',labels[key]+' ('+(entry?tool.id:'新登记')+')');
                if(entry)fields.id.querySelector('input').readOnly=true;
                const status=create('select');status.setAttribute('aria-label','手动可用性');
                for(const [value,name] of Object.entries(states)){const o=create('option',name);o.value=value;status.append(o);}
                status.value=tool.availability||'unknown';
                const save=control(entry?'保存':'登记',()=>{
                    const value=Object.fromEntries(Object.entries(fields).map(([key,field])=>[key,field.querySelector('input').value.trim()]));
                    value.availability=status.value;
                    if(!/^[a-z0-9][a-z0-9._-]{0,63}$/.test(value.id)||!value.name||!value.description||!value.invocation){
                        message('请填写有效的工具 ID、名称、用途和调用说明。');return;
                    }
                    if(!entry&&entries.some(e=>e.tool.id===value.id)){message('工具 ID 已登记，请编辑原记录。');return;}
                    return action('external-tools-put',{revision:data.revision,tool:value});
                });
                const reconfirm=entry && tool.availability!=='unknown'
                    ? control('再次确认'+(tool.availability==='available'?'可用':'不可用'),()=>
                        action('external-tools-put',{revision:data.revision,tool,reconfirm:true}),{soft:true}) : null;
                const remove=entry?control('移除登记',()=>action('external-tools-remove',{revision:data.revision,id:tool.id}),
                    {soft:true,impact:'仅移除登记，不卸载工具或删除文件。'}):null;
                return el('details','fold sect',create('summary',entry?tool.name+' · '+tool.id+' · '+states[tool.availability]:'登记外部工具'),
                    ...Object.values(fields),el('label','management-field','手动可用性',status),
                    entry?create('p','最近登记：'+time(entry.updated_at * 1000)+'；状态确认：'+(entry.availability_reported_at==null?'未确认':time(entry.availability_reported_at * 1000)),'sub'):null,
                    el('div','line manage-foot',save,reconfirm,remove));
            }
            body.replaceChildren(create('p','只登记已经存在的工具及其 Skill；不会安装、探测或执行工具。请勿填写凭据。','sub'),
                ...entries.map(editor),entries.length<64?editor(null):create('p','已达登记数量上限。','sub'));
        } else if(page==='environment'||page==='processes') {
            return drawSnapshot(ticket);
        } else if(page==='power') {
            const data=await read('power-info');if(ticket!==generation)return;
            const mac=field('MAC 地址',''),broadcast=field('广播地址','255.255.255.255');
            const names={shutdown:['关机','关机后要到现场开机，或者用网络唤醒。'],reboot:['重启设备','重启期间连不上这台设备。'],sleep:['让设备休眠','休眠后连不上它，要到现场或用网络唤醒。']};
            body.replaceChildren(...[...data.supported.map(a=>row(names[a][0],names[a][1],control(names[a][0],()=>action('power-action',{action:a},false),
                    {impact:'正在运行的程序和连接会中断，没保存的内容可能丢失。'}))),
                data.supported.length?null:create('p','这台设备上的运行账户不能关机或重启。','sub'),
                data.job&&jobText(data.job)?create('p',sentence('上次操作',jobText(data.job),data.job.message),'sub'):null,
                row('网络唤醒','从 '+label+' 向同一网络里的另一台设备发送唤醒包，对方要支持并已开启这项功能。',mac,broadcast,
                    control('发送唤醒包',()=>action('power-wake',{mac:mac.querySelector('input').value,broadcast:broadcast.querySelector('input').value},false)))].filter(Boolean));
        } else if(page==='network') {
            const data=await read('network');if(ticket!==generation)return;
            const peers=data.peers.map(p=>el('tr','',rowCell(p.name),rowCell(p.checking?WeviarUI.state('连接中','busy'):p.online?WeviarUI.state('能连上','good'):WeviarUI.state('没有连上')),
                rowCell(route(p.route)||'未知'),rowCell(p.elapsed_ms==null?'未知':p.elapsed_ms+' ms'),rowCell(time(p.checked)),
                rowCell(el('div','line row-actions',control('检查连接',()=>action('network-check',{peer:p.endpoint},false),{kind:'plain'})))));
            const transfers=data.transfers.map(t=>row(t.name||t.id,resourceBytes(t.bytes)+'，共 '+resourceBytes(t.total)+'，'+speedText(t.speed)));
            body.replaceChildren(create('h3','从 '+(data.hostname||label)+' 看到的设备'),create('p','耗时包含 SSH 握手和读取状态，不是单纯的网络延迟。','sub'),
                peers.length?el('div','table-wrap',makeTable(['设备','状态','连接方式','耗时','上次检查',''],peers)):create('p','它还没有连接过其他设备。','sub'),
                ...(transfers.length?[create('h3','正在传输'),...transfers]:[]),
                el('details','fold sect',create('summary','网络接口'),create('pre',data.interfaces||'没有取得网络接口信息','management-log')));
        } else if(page==='config') {
            // 本机的接入开关和端口在本机设置里，不经过远程管理。
            if(target.id==='local'){
                body.replaceChildren(routePanel(device,ticket));
                return;
            }
            // The local route editor must also work when the remote port read stalls.
            const remote=el('div','',create('p','正在读取 SSH 端口…','sub'));
            body.replaceChildren(routePanel(device,ticket),remote);
            if(deviceState(device.id).offline){
                remote.textContent='设备恢复连接后可以更改 SSH 端口。';
                return;
            }
            read('config').then(data=>{
                if(ticket!==generation || remote.parentElement!==body)return;
                const port=field('SSH 端口',data.port,'number',true);
                const draft=positions.get('config')?.fields.get('SSH 端口');
                if(draft!==undefined)port.querySelector('input').value=draft;
                remote.replaceChildren(row('SSH 端口',data.message || (data.running?'正在接受连接。':'没有启用接入。'),port,
                    control('更改端口',()=>action('receiver-port',{port:port.querySelector('input').valueAsNumber},false),
                        {title:'更改 SSH 端口',soft:true,impact:'会核对主机密钥，并短暂断开现在的连接。'})));
            },error=>{if(ticket===generation)remote.textContent='未能读取 SSH 端口。'+error.message;});
        } else if(page==='logs') {
            const kinds=[['node','织域'],['update','更新'],['receiver','接入'],['connections','连接'],['agent-claude','Claude Code'],['agent-codex','Codex'],['power','电源']];
            const pre=create('pre','','management-log'), select=create('select','','input'), seg=el('div','seg');
            const print=r=>{pre.textContent=(r.truncated?'只显示最近的内容\n':'')+(r.text||'还没有日志');};
            const load=async(op,params)=>{
                if(pending)return;
                const current=generation;setPending(true,true);
                try{const r=await call(op,params);if(current===generation)print(r);}
                catch(e){if(current===generation)message(e.message);}
                finally{if(current===generation)setPending(false);}
            };
            const mark=kind=>{for(const item of seg.children)item.setAttribute('aria-pressed',String(item.dataset.kind===kind));};
            for(const [kind,name] of kinds){
                const item=button(name,()=>{select.value='';mark(kind);return load('logs',{kind});});
                item.dataset.kind=kind;
                seg.append(item);
            }
            seg.setAttribute('role','group');seg.setAttribute('aria-label','日志种类');
            mark('node');
            print(await read('logs',{kind:'node'}));if(ticket!==generation)return;
            const transfers=await read('transfer-list');if(ticket!==generation)return;
            select.setAttribute('aria-label','某次复制的日志');
            const placeholder=create('option','某次复制的日志');placeholder.value='';select.append(placeholder);
            for(const job of transfers.jobs||[]){const o=create('option',job.name);o.value=job.id;select.append(o);}
            select.addEventListener('change',()=>{if(select.value){mark('');load('transfer-log',{job:select.value});}});
            body.replaceChildren(el('div','line',seg,transfers.jobs?.length?select:null),pre);
        }
    }
    function snapshotKey() {
        return [target.id, target.connection || '', page, page === 'processes' ? processQuery : ''].join('/');
    }
    function renderSnapshot(data) {
        const body=$m('body');
        if(page==='environment') {
            body.replaceChildren(create('p',data.refreshing?'正在检测版本…':data.sampled_at?WeviarUI.updated(data.sampled_at):'','sub'),
                ...data.tools.map(t=>el('div','row',create('span',t.name,'grow'),create('span',t.installed?t.version||'已安装，版本未知':'没有安装','sub'))));
        } else {
            if (!body.querySelector('.management-processes')) {
                const search=field('进程名称或编号',processQuery,'text',true);
                search.querySelector('input').placeholder='进程名称或编号';
                const apply=()=>{processQuery=search.querySelector('input').value;refresh();};
                search.querySelector('input').addEventListener('keydown',e=>{if(e.key==='Enter'&&!e.isComposing){e.preventDefault();apply();}});
                body.replaceChildren(el('div','line',search,control('搜索',apply),create('span','','sub management-process-count')),
                    el('div','table-wrap management-processes'),create('p','','meta management-process-note'));
            }
            const count=data.processes.length<data.total?'共 '+data.total+' 个，显示前 '+data.processes.length+' 个':'共 '+data.total+' 个';
            body.querySelector('.management-process-count').textContent=count;
            body.querySelector('.management-process-note').textContent=data.cpu_note||'';
            body.querySelector('.management-processes').replaceChildren(makeTable(['进程','编号','CPU','内存',''],data.processes.map(p=>{
                    const stop=control('结束',()=>action('process-terminate',{pid:p.pid,identity:p.identity}),
                        {title:'结束进程',ask:'在 '+label+' 上结束进程 '+p.name+'（'+p.pid+'）？',impact:'没保存的数据可能丢失。',kind:'plain'});
                    stop.setAttribute('aria-label','结束进程 '+p.name+'（'+p.pid+'）');
                    stop.disabled=!p.identity||p.pid<=1||p.pid===data.protected_pid;
                    return el('tr','',rowCell(create('span',p.name,'mono')),rowCell(String(p.pid)),rowCell(p.cpu==null?'未知':p.cpu.toFixed(1)+'%'),rowCell(resourceBytes(p.memory)),
                        rowCell(el('div','line row-actions',stop)));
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
    function needsDirectChoice(status) {
        return batchProvider!=='direct' && status?.id!==batchProvider && status?.version &&
            !status.capabilities?.includes('node.update-staged.v1') && selectedVersion(batchCatalog,status);
    }
    function batchVersion(status) {
        if (!batchCatalog?.latest || !status?.version || status.error || status.updating || status.copying || status.busy) return null;
        if (needsDirectChoice(status))return null;
        if (batchCatalog.latest.includes('-alpha.')&&!status.capabilities?.includes('node.update-alpha.v1')) return null;
        return selectedVersion(batchCatalog,status);
    }
    function batchResult(status) {
        if (status?.error || status?.progress) return status.error || status.progress;
        if (!status) return '正在读取';
        if (status.updating) return status.distributions?.some(j=>['queued','downloading','transferring','verifying','installing'].includes(j.phase))?'正在发送安装包':jobText(status.update)||'正在更新';
        if (batchVersion(status)) return '有新版本';
        if (status.copying || status.busy) return '正在复制文件或更新接入，稍后再更新';
        if (batchCatalog?.latest?.includes('-alpha.')&&!status.capabilities?.includes('node.update-alpha.v1')) return '要先更新到支持实验版的版本';
        if (needsDirectChoice(status))return '不支持代下载，请选择由设备自己下载';
        if (batchCatalog?.latest && compareVersions(status.version,batchCatalog.latest) >= 0) return '已是最新版本';
        if (batchCatalog?.latest) return '没有适合这个系统的安装包';
        if (batchCatalog) return '还没有正式版本';
        return '还没有检查更新';
    }
    function drawBatch() {
        const ready=t=>batchSelected.has(t.id)&&batchVersion(batchStatus.get(t.id));
        const rows=batchRows.map(t=>{
            const check=create('input');check.type='checkbox';check.checked=batchSelected.has(t.id);check.disabled=pending;
            check.setAttribute('aria-label','选择 '+t.name);
            check.addEventListener('change',()=>{
                if(check.checked)batchSelected.add(t.id);else batchSelected.delete(t.id);
                install.disabled=pending||!batchRows.some(ready);
            });
            const status=batchStatus.get(t.id), next=batchVersion(status);
            return el('tr','',rowCell(check),rowCell(deviceTag(t.id)),rowCell(status?.version||t.version||'未知'),
                rowCell(batchResult(status)),rowCell(next?next+(usesProvider(t,status,batchProvider)?'':'，由它自己下载'):''));
        });
        const alpha=batchCatalog?.latest?.includes('-alpha.');
        const install=control(alpha?'安装实验版 '+batchCatalog.latest:'更新选中的设备',()=>runBatch('update-install'),
            {title:alpha?'安装实验版 '+batchCatalog.latest:'更新选中的设备',ask:'更新选中的设备？',soft:true,kind:'primary',
             impact:'会依次安装新版本并重启各设备的织域服务，连接会中断一会儿。持久终端里的程序继续运行。'});
        install.disabled=pending||!batchRows.some(ready);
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
        const fold=el('details','fold',create('summary','实验版更新'),row('按版本号检查','实验版用来提前试用，可能不稳定。',alphaInput,alphaCheck));
        fold.open=Boolean(alpha)||Boolean($m('body').querySelector('details.fold')?.open);
        $m('body').replaceChildren(
            el('div','line',provider,control('检查更新',()=>runBatch('update-check')),selection,install,
                batchCatalog?.latest?create('span',(alpha?'实验版 ':'最新的正式版本是 ')+batchCatalog.latest,'sub'):null),
            el('div','table-wrap',makeTable(['','设备','版本','状态','可以更新到'],rows)),fold);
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
        message(op==='update-install'?'正在更新选中的设备。可以离开这一页，请不要关闭或刷新页面。':op==='update-check'?'正在检查更新…':'正在读取各设备的版本…');
        function save(target,status) {
            if(!current())return;
            batchStatus.set(target.id,{...status,id:target.id});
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
                save(target,{...status,progress:'已开始，等待进度'});
            } catch(error) {
                rejected=error.message;
                // 对方切换版本时可能收不到响应。先确认它的状态，再决定能不能重试。
                save(target,{...status,progress:'正在确认有没有开始'});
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
                    save(target,{...status,progress:'暂时连不上，等它恢复'});
                    if(target.id==='local')await load().catch(()=>{});
                }
            }
            if(current()){
                unconfirmed=true;
                save(target,{...status,error:'还不确定有没有装好，请刷新后再看'});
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
            // 所有设备都装好以后才更新本机，最后才更新下载安装包的那台设备。
            if(local&&current()&&!unconfirmed){
                await install(local);
                if(providerTarget&&current()&&!unconfirmed)await load().catch(()=>{});
            }
            if(providerTarget&&current()&&!unconfirmed){
                const rebound=bindTarget(providerTarget.id);
                if(rebound.connection)await install({...providerTarget,...rebound});
                else {unconfirmed=true;save(providerTarget,{...batchStatus.get(providerTarget.id),error:'连接还没有恢复，请刷新后再更新'});}
            }
            if(current()&&unconfirmed&&(local||providerTarget))message('有设备还不确定有没有装好，所以本机或下载安装包的设备没有开始更新。');
            else if(current()&&(op!=='update-check'||batchCatalog))message('');
        } finally {
            if(current()){setPending(false);drawBatch();}
        }
    }
    /* 面板放在哪里 */
    function reset(){
        resetViews();
        generation++;routeToken++;confirming=false;clearTimeout(monitorTimer);clearTimeout(snapshotTimer);setPending(false);
    }
    function shut(){
        if(!dialog.open)return;
        if(dialog.place==='batch')document.getElementById('devices-batch').hidden=true;
        dialog.open=false;dialog.place='';
        reset();
    }
    function mount(place,id,key){
        shut();
        reset();
        const panel=$m('panel');
        if(place==='batch')document.getElementById('devices-batch').append(panel);
        else document.getElementById('manage-away').after(panel);
        dialog.open=true;dialog.place=place;
        target=id?bindTarget(id):null;page=key;processQuery='';singleCatalog=null;
        label=id==='local'?snapshot.local.name||'本机':id?peerName(findPeer(id)):'选中的设备';
        singleProvider=id&&id!=='local'&&supportsUpdate(id,'node.update-staged.v1')&&supportsUpdate('local','node.update-provider.v1')?'local':'direct';
        message('');
        $m('body').replaceChildren();
        nav();
    }
    // 批量更新由这个页面逐台推进，进行中不让别的内容占用面板。
    const batchBusy=()=>dialog.open&&dialog.place==='batch'&&pending;
    function unavailable(id){
        if(batchBusy())return ['正在更新设备','更新由这个页面逐台进行。请到「全部设备」查看进度，结束后再来。'];
        if(id==='local')return '';
        const peer=findPeer(id), node=peer?.result?.node||peer?.last_node;
        if(!peer)return ['等待授权','本机正在同步成员名册，完成后才能管理这台设备。'];
        const same=dialog.open&&dialog.place==='device'&&target.id===id;
        // 更新和重启期间会短暂离线，已经打开的面板要留着显示进度。
        if(!bindTarget(id).connection||!same&&!node)return ['还没有连上这台设备','检查连接后再试。'];
        if(!same&&deviceState(id).offline)return ['现在连不上这台设备','检查连接后再试。'];
        if(node&&!node.capabilities?.includes('node.management.v1'))return ['不能从这里管理这台设备','它的织域版本太旧。先在那台设备上更新一次，之后就能在这里维护。'];
        return '';
    }
    // 设备页每次重画都会调用。设备、连接和分类都没变时什么也不做。返回不能管理的原因。
    function view(id,next,key){
        const localRoutes=next==='settings' && key==='config' && !batchBusy() && bindTarget(id).connection;
        const reason=localRoutes?'':unavailable(id);
        if(reason){
            if(dialog.place==='device')shut();
            return reason;
        }
        if(dialog.open&&dialog.place==='device'&&target.id===id&&target.connection===bindTarget(id).connection){
            if(page!==key)turn(key,next);
            return '';
        }
        group=next;
        mount('device',id,key);
        refresh();
        return '';
    }
    function leave(){ if(dialog.place==='device')shut(); }
    function openBatch(){
        if(!snapshot||batchBusy())return;
        mount('batch',null,'batch');
        document.getElementById('devices-batch').hidden=false;
        batchRows=batchTargets();
        batchProvider=supportsUpdate('local','node.update-provider.v1')?'local':'direct';
        batchCatalog=null;
        batchSelected.clear();batchStatus.clear();
        $m('title').textContent='更新设备';
        $m('context').textContent='先检查更新，再选择要更新的设备。会逐台安装，并核对每台的结果。';
        drawBatch();runBatch('status');
    }
    document.getElementById('manage-batch').addEventListener('click',openBatch);
    $m('close').addEventListener('click',()=>shut());
    document.addEventListener('wevia-connections-invalidated', event => {
        if (!dialog.open || !event.detail.has(target?.id)) return;
        const interrupted=pending&&!readingPage;
        shut();
        // 设备页会随后用新的连接重新读取，只有正在进行的操作需要提醒。
        if(interrupted)show('operation-message', '设备的连接已经变化，请重新核对刚才的操作', 'warn');
    });
    document.addEventListener('wevia-management-jobs',()=>{
        if(target?.id==='local')pageReads?.clear();
        if(dialog.open&&target?.id==='local'&&['agents','power'].includes(page)&&!pending&&!confirming)refresh();
    });
    $m('refresh').addEventListener('click',()=>{
        if (pending || confirming) return;
        if(['environment','processes'].includes(page)){
            const ticket=generation;
            setPending(true,true);
            drawSnapshot(ticket,true).catch(error=>{if(ticket===generation)message(error.message);})
                .finally(()=>{if(ticket===generation)setPending(false);});
        }else refresh();
    });
    return {openBatch,view,leave,parts:tab=>groups[tab],page:()=>dialog.place==='device'?page:'',readTasks,clearTasks};
})();

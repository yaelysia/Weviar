const assert = require('node:assert/strict');
const {spawnSync} = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {pathToFileURL} = require('node:url');
const test = require('node:test');

async function exerciseNode() {
    const $id = id => document.getElementById(id);
    const clickText = (root, label) => {
        const button = [...root.querySelectorAll('button')].find(item => item.textContent.trim() === label);
        if (!button || button.disabled) throw Error('Missing enabled button: ' + label);
        button.click();
    };
    const check = (condition, message) => { if (!condition) throw Error(message); };
    const tick = ms => new Promise(resolve => setTimeout(resolve, ms));
    async function until(condition, message) {
        for (let i = 0; i < 150; i++) { if (condition()) return; await tick(10); }
        throw Error(message);
    }
    const peerId = 'a'.repeat(64), sharedId = 'b'.repeat(64);
    const sessionId = '1234567890abcdef', secondId = 'abcdef1234567890';
    const caps = ['terminal.ssh', 'terminal.sessions', 'agent.codex', 'agent.codex.delegate', 'agent.claude-code', 'agent.claude-code.console'];
    const local = {name: 'Desk', platform: 'windows', version: '0.8.7', running: true, ssh_port: 22, ssh_public_key: 'ssh-ed25519 fixture', capabilities: caps};
    const peer = {endpoint: peerId, ssh_user: 'ubuntu', name: 'server', last_checked: new Date().toISOString(),
        last_seen: new Date().toISOString(), result: {route: 'direct', node: {name: 'Server', platform: 'linux', version: '0.8.7', capabilities: caps}, ssh_command: 'ssh -F fixture peer'}};
    const panel = {local, peers: [peer], directory: [{id: peerId, name: 'Server', platform: 'linux', capabilities: caps},
        {id: sharedId, name: 'Shared only', platform: 'darwin', capabilities: caps}], csrf: 'fixture', can_exit: true,
        custom_name: 'Desk', update: {phase: 'available', latest: '0.8.8'}, agent_skills: ['codex'],
        claude_discovery: {label: 'Claude Code 可用', message: 'fixture'}};
    const calls = [];
    let sessions = [{id: sessionId, pid: 24831, attached: false}];
    let listMode = 'deferred', finishFirstList, copied, opened, launchCommand = '';
    const narrow = window.innerWidth < 500;
    window.confirm = () => true;
    window.open = () => ({closed: false, opener: null, location: {replace(url) { opened = url; }}, close() {}});
    Object.defineProperty(navigator, 'clipboard', {configurable: true, value: {
        async writeText(value) { copied = value; }
    }});
    function checkTableFits(container, rowClass) {
        const bounds = container.getBoundingClientRect();
        check(container.scrollWidth <= container.clientWidth + 1, rowClass + ' table overflows at ' + innerWidth);
        for (const row of container.querySelectorAll(rowClass)) {
            check(row.scrollWidth <= row.clientWidth + 1, rowClass + ' row clips content at ' + innerWidth);
            for (const control of row.querySelectorAll('button')) {
                const rect = control.getBoundingClientRect();
                check(rect.width > 0 && rect.left >= bounds.left - 1 && rect.right <= bounds.right + 1,
                    control.textContent + ' clipped at ' + innerWidth);
            }
        }
    }
    window.fetch = async (url, options = {}) => {
        check(url === '/api/nodes', 'unexpected endpoint ' + url);
        let value = panel;
        if (options.body) {
            const p = JSON.parse(options.body);
            check(options.headers['X-Workbench-Node'] === 'fixture', 'lost node CSRF');
            calls.push(p);
            value = {accepted: true};
            if (p.action === 'terminal-list') {
                if (listMode === 'deferred') {
                    await new Promise(resolve => { finishFirstList = resolve; });
                    return new Response(JSON.stringify({error: '读取超时'}), {status: 503});
                }
                if (listMode === 'error') return new Response(JSON.stringify({error: '读取超时'}), {status: 503});
                value = {sessions: listMode === 'empty' ? [] : sessions};
            }
            else if (p.action === 'terminal') value = {launched: false, ssh_command: launchCommand};
            else if (p.action === 'claude-open') value = {url: 'http://127.0.0.1:18776/'};
            else if (p.action === 'check') value = {accepted: true};
            else if (p.action === 'exit-node') return new Response(JSON.stringify({error: '正在安装更新'}), {status: 400});
            else if (p.action === 'terminal-new') {
                const session = {id: secondId, pid: 25001, attached: false};
                sessions = [session, ...sessions]; value = {session};
            } else if (p.action === 'terminal-attach') value = {launched: false, ssh_command: 'ssh -F fixture peer attach ' + p.session_id};
            else if (p.action === 'terminal-close') sessions = sessions.filter(s => s.id !== p.session_id);
            else if (p.action === 'rename-node') { local.name = p.name; panel.custom_name = p.name; }
            else if (p.action !== 'refresh' && p.action !== 'recheck') throw Error('unexpected action ' + p.action);
        }
        return new Response(JSON.stringify(value));
    };
    await new Promise(resolve => document.addEventListener('DOMContentLoaded', resolve, {once:true}));
    await until(() => !$id('add-peer').disabled, 'node snapshot not rendered');
    const nav = $id('workspace-tabs');
    check(!$id('overview-view').hidden && $id('device-view').hidden, 'overview is not a separate initial workspace');
    clickText(nav, '设备');
    const topRect = nav.getBoundingClientRect();
    check(topRect.top === 0 && topRect.height === 48, 'global navigation is not in the 48px header');
    check($id('node-toolbar').getBoundingClientRect().height === 49, 'tool row does not match storage height');
    check($id('devices').querySelectorAll('.device-group').length === 3, 'missing paired/shared groups');
    const device = name => [...$id('devices').querySelectorAll('.device-button')].find(row => row.querySelector('.device-label').textContent === name);
    device('Shared only').click();
    check($id('edit-peer').disabled && !$id('capabilities').textContent.includes('管理会话'), 'shared directory grants unauthorized actions');
    check($id('capabilities').textContent.includes('在本机配对'), 'no pairing entry for shared device');
    device('Server').click();
    check($id('device-facts').textContent.includes('ubuntu') && $id('device-facts').textContent.includes('Iroh IP 直连'), 'missing actual connection fields');
    $id('node-details-toggle').click();
    check($id('connection-details').hidden, 'details did not collapse');
    $id('node-details-toggle').click();
    check(!$id('connection-details').hidden, 'details did not return');
    const sidebar = document.querySelector('.workspace-content>.sidebar');
    check(narrow ? sidebar.getBoundingClientRect().width > 0 && sidebar.getBoundingClientRect().width < 170
        : Math.round(sidebar.getBoundingClientRect().width) === 236, 'rail differs from storage width');
    if (window.parent !== window) check(innerWidth === 360, 'narrow regression did not run at 360px');
    check($id('node-rail-toggle').querySelector('.ui-icon').getBoundingClientRect().width <= 20, 'rail toggle icon was expanded as a sidebar');
    $id('node-rail-toggle').click();
    check(sidebar.getBoundingClientRect().width === 0, 'rail toggle did not hide navigation');
    $id('node-rail-toggle').click();
    clickText(nav, '本机连接设置');
    check(!$id('setting-ssh').hidden && $id('setting-name').hidden && $id('devices').hidden, 'settings categories not isolated');
    const category = name => [...$id('settings-nav').querySelectorAll('button')].find(row => row.textContent.trim() === name);
    category('设备名称').click();
    $id('node-name').value = 'Desk renamed';
    category('SSH 接入').click();
    check($id('local-port').disabled && !$id('disable').hidden && $id('local-key').value === local.ssh_public_key, 'SSH settings lost backend state');
    category('设备名称').click();
    check($id('node-name').value === 'Desk renamed', 'switching categories discarded a draft');
    $id('name-form').requestSubmit();
    await until(() => local.name === 'Desk renamed' && !$id('save-name').disabled, 'rename not accepted');
    check(calls.some(p => p.action === 'rename-node' && p.name === 'Desk renamed'), 'rename changed its API');
    category('本机配对').click();
    const pairRow = $id('pairs').querySelector('.pair-row');
    check(pairRow && pairRow.querySelector('.pair-name').textContent.includes('Server')
        && pairRow.querySelector('.pair-account').textContent === 'ubuntu'
        && pairRow.querySelector('.pair-state').textContent.includes('在线'), 'paired device columns do not reflect node snapshot');
    check($id('pairs').querySelector('.pair-table-head').children.length === 4, 'paired device table does not have four columns');
    checkTableFits($id('pairs'), '.pair-row');
    clickText(pairRow, '编辑');
    check($id('pair-dialog').open && $id('peer-endpoint').value === peerId && $id('peer-user').value === 'ubuntu', 'edit action used wrong pairing');
    $id('pair-close').click();
    clickText(pairRow, '探测');
    await until(() => calls.some(p => p.action === 'check' && p.endpoint === peerId) && !operation, 'probe lost paired endpoint');
    category('Claude Code').click();
    const ccButton = () => $id('settings-claude-action').querySelector('button');
    local.capabilities = caps.filter(cap => cap !== 'agent.claude-code.console');
    await load();
    check(ccButton().disabled && $id('settings-claude-console-note').textContent.includes('尚未公布'), 'missing capability permits console launch');
    local.capabilities = caps;
    await load();
    check(!ccButton().disabled, 'available local console entry is disabled');
    ccButton().click();
    await until(() => opened === 'http://127.0.0.1:18776/' && !operation, 'local Claude console did not use returned URL');
    check(calls.filter(p => p.action === 'claude-open').length === 1
        && calls.find(p => p.action === 'claude-open').endpoint === 'local', 'settings launched wrong console');
    clickText(nav, '本机连接设置');
    category('织域更新').click();
    check(!$id('wevia-update-install').hidden && $id('wevia-installed-version').textContent.includes('0.8.7'), 'update controls lost');
    check(!$id('local-service').hidden && $id('local-service').textContent.includes('独立持久会话')
        && $id('setting-updates').textContent.includes('安装更新与文件复制互斥'), 'service/update explanation missing');
    $id('exit-node-service').click();
    await until(() => calls.some(p => p.action === 'exit-node') && !operation, 'service exit did not use original API');
    check($id('api-error').textContent.includes('正在安装更新') && !$id('node-workspace').hidden, 'failed exit did not preserve panel');
    check(nav.getBoundingClientRect().top === topRect.top, 'settings moved global tabs');
    $id('back-device').click();
    device('Server').click();
    peer.result.ssh_command = '';
    await load();
    clickText($id('capabilities'), '打开终端');
    await until(() => !operation && !$id('work-launch-card').hidden, 'SSH operation card missing');
    const commandTool = () => [...$id('work-actions').querySelectorAll('button')].find(b => b.textContent.trim() === '复制连接命令');
    check(!$id('work-command-panel').hidden && !$id('work-command').value && $id('copy-command').disabled
        && commandTool().disabled, 'unknown SSH command is treated as available');
    launchCommand = 'ssh -F actual-fixture -tt peer';
    $id('work-terminal-open').click();
    await until(() => $id('work-command').value === launchCommand && !operation, 'SSH card did not return backend command');
    commandTool().click();
    await until(() => copied === launchCommand, 'toolbar did not copy backend SSH command');
    check(calls.filter(p => p.action === 'terminal').every(p => p.endpoint === peerId), 'SSH card changed target device');
    device('Server').click();
    clickText($id('capabilities'), '管理会话');
    await until(() => finishFirstList, 'initial session list request missing');
    check($id('work-sessions').textContent.includes('正在读取终端会话'), 'pending request not displayed as loading');
    finishFirstList();
    await until(() => !operation && $id('work-sessions').textContent.includes('读取终端会话失败'), 'failed session list did not display error');
    check(!$id('work-sessions').textContent.includes('正在读取终端会话'), 'failed request remained in loading state');
    listMode = 'empty';
    clickText($id('work-actions'), '刷新列表');
    await until(() => !operation && $id('work-sessions').textContent.includes('暂无终端会话'), 'empty list not distinguished from failure');
    listMode = 'ready';
    clickText($id('work-actions'), '刷新列表');
    await until(() => $id('work-sessions').querySelector('.session-row') && !operation, 'terminal session list missing');
    check($id('work-launch-card').hidden, 'SSH card leaked into terminal session view');
    checkTableFits($id('work-sessions'), '.session-row');
    listMode = 'error';
    clickText($id('work-actions'), '刷新列表');
    await until(() => !operation && $id('work-sessions').textContent.includes('上次读取结果'), 'refresh failure lost stale-result indication');
    check($id('work-sessions').querySelector('.session-row'), 'refresh failure discarded prior list');
    listMode = 'ready';
    clickText($id('work-actions'), '刷新列表');
    await until(() => !operation && !$id('work-sessions').textContent.includes('读取终端会话失败'), 'retry did not clear list error');
    check($id('work-sessions').textContent.includes('24831'), 'PID was not rendered from backend');
    const selectedTool = [...$id('work-actions').querySelectorAll('button')].find(b => b.textContent.trim() === '接回');
    check(selectedTool.disabled, 'toolbar could attach without selecting a session');
    $id('work-sessions').querySelector('.session-name').click();
    clickText($id('work-actions'), '接回');
    await until(() => $id('work-command').value.includes(sessionId) && !operation, 'attach did not return the backend command');
    check(calls.some(p => p.action === 'terminal-attach' && p.endpoint === peerId && p.session_id === sessionId), 'wrong selected session');
    clickText($id('work-actions'), '新建终端');
    await until(() => $id('work-sessions').textContent.includes('25001') && calls.some(p => p.action === 'terminal-attach' && p.session_id === secondId) && !operation, 'new terminal did not auto-attach');
    const second = [...$id('work-sessions').querySelectorAll('.session-name')].find(b => b.title === secondId);
    second.click(); clickText($id('work-actions'), '结束');
    await until(() => !$id('work-sessions').textContent.includes('25001') && !operation, 'close did not remove the selected session');
    check(calls.some(p => p.action === 'terminal-close' && p.session_id === secondId), 'closed the wrong session');
    check(nav.getBoundingClientRect().top === topRect.top && nav.getBoundingClientRect().height === topRect.height, 'work view moved the header');
    check(new Set([...document.querySelectorAll('[id]')].map(el=>el.id)).size === document.querySelectorAll('[id]').length, 'duplicate control IDs');
}

async function exerciseClaude() {
    const $id = id => document.getElementById(id);
    const check = (condition, message) => { if (!condition) throw Error(message); };
    const tick = ms => new Promise(resolve => setTimeout(resolve, ms));
    async function until(condition, message) {
        for (let i = 0; i < 150; i++) { if (condition()) return; await tick(10); }
        throw Error(message);
    }
    const sid = '11111111-1111-4111-8111-111111111111', calls = [];
    const config = {name:'Wevia',workspace:'/work/wevia',host:'local',model:'',effort:'',message_mode:'steer',
        system_prompt:'',quota_resume_prompt:'',auto_resume_on_limit:true};
    const project = {id:'fixture',route_id:'fixture',config,state:{phase:'idle',connected:true,cli_alive:true,session_id:sid,
        native:{api_version:2,permission_mode:'auto'},last_usage:{input_tokens:1000,output_tokens:284}},
        messages:[{id:'message',kind:'assistant',text:'接口保持原有语义。'}],jobs:[],changes:[],local_changes:[],
        activity:{tools:[],tasks:[]},session_title:'统一界面',now:new Date().toISOString()};
    window.EventSource = class { addEventListener(){} close(){} };
    window.fetch = async (url, options = {}) => {
        const api = url.split('?')[0], payload = options.body ? JSON.parse(options.body) : null;
        calls.push({api,payload});
        let data;
        if (api === '/api/projects') data = {projects:[{id:'fixture',name:config.name,workspace:config.workspace}],selected:'fixture',quota:null};
        else if (api === '/api/project') data = project;
        else if (api === '/api/settings') data = {revision:'fixture',config};
        else if (api === '/api/sessions') data = {sessions:[{session_id:sid,title:'统一界面',alive:true,phase:'idle'}]};
        else if (api === '/api/token-usage') data = {};
        else if (api === '/api/message') data = {accepted:true};
        else if (api === '/api/connect') data = {message:'已请求连接'};
        else throw Error('unexpected Claude endpoint '+url);
        return new Response(JSON.stringify(data));
    };
    await new Promise(resolve => document.addEventListener('DOMContentLoaded',resolve,{once:true}));
    await until(() => $id('desktop-sessions').textContent.includes('统一界面') && $id('chat').textContent.includes('接口保持原有语义'), 'project/session fixture did not render');
    check(document.querySelector('.desktop-global-header').getBoundingClientRect().height === 48, 'Claude header height differs');
    check(document.querySelector('.desktop-global-tools').getBoundingClientRect().height === 49, 'Claude toolbar height differs');
    check($id('workspace-sidebar').getBoundingClientRect().top === 97, 'Claude rail is not under toolbar');
    check($id('desktop-execution-device').textContent.includes('执行设备测试'), 'execution device missing');
    check($id('history-load').parentElement === $id('desktop-session-tools') && $id('connect-button').parentElement === $id('desktop-session-tools'), 'session controls lost their visible toolbar');
    check($id('native-mode').closest('#message-form') && $id('runtime-open').closest('#message-form'), 'composer native controls were detached');
    $id('workspace-settings').click();
    check($id('workspace-settings-dialog').open, 'project settings dialog no longer accessible');
    await until(() => $id('cfg-name').value === 'Wevia' && $id('settings-message').textContent === '已载入项目设置', 'project settings failed to load: ' + $id('settings-message').textContent);
    $id('desktop-settings-close').click();
    if (!document.body.classList.contains('rail-open')) $id('desktop-details').click();
    check($id('quota-value').closest('.desktop-rail-usage') && $id('quota-value').textContent === '—', 'details rail should display real unknown usage');
    $id('desktop-usage-open').click();
    await until(() => $id('desktop-usage').matches(':popover-open') && $id('quota-value').closest('#desktop-usage'), 'usage popover lost live metrics');
    $id('desktop-usage').hidePopover();
    await until(() => $id('quota-value').closest('.desktop-rail-usage'), 'metrics did not return to rail');
    $id('desktop-details').click();
    check($id('quota-value').closest('#desktop-usage') && $id('evidence').getBoundingClientRect().width === 0, 'closing details hid usage permanently');
    $id('message-input').value='仅测试 UI 请求';
    $id('message-form').requestSubmit();
    await until(() => calls.some(c=>c.api==='/api/message') && !$id('send-button').disabled, 'send control no longer works');
    check(calls.find(c=>c.api==='/api/message').payload.text === '仅测试 UI 请求', 'message payload changed');
    check(calls.filter(c=>c.api==='/api/message').length === 1, 'duplicate message event');
    check(new Set([...document.querySelectorAll('[id]')].map(el=>el.id)).size === document.querySelectorAll('[id]').length, 'duplicate controls in Claude UI');
    const entry = $id('project-sync-entry');
    entry.dataset.phase = 'synced';
    const normal = getComputedStyle(entry).color;
    entry.dataset.phase = 'conflict';
    const warning = getComputedStyle(entry).color;
    entry.dataset.phase = 'disconnected';
    const error = getComputedStyle(entry).color;
    check(warning !== normal && error !== normal && error !== warning, 'sync conflict/error lost semantic colors');
    const feedback = $id('project-sync-feedback'), editor = $id('project-sync-result');
    feedback.dataset.state = 'error'; editor.setAttribute('aria-invalid', 'true');
    check(getComputedStyle(feedback).color === error && getComputedStyle(editor).borderTopColor === error,
        'sync validation error no longer uses error color');
}


async function exerciseManagement() {
    const $id = id => document.getElementById(id);
    const check = (condition, message) => { if (!condition) throw Error(message); };
    const until = async (condition, message) => {
        for (let i=0;i<150;i++){if(condition())return;await new Promise(r=>setTimeout(r,10));}
        throw Error(message);
    };
    const click = (root,name) => {
        const b=[...root.querySelectorAll('button')].find(b=>b.textContent.trim()===name);
        check(b&&!b.disabled,'Missing enabled '+name);b.click();
    };
    const endpoint='a'.repeat(64), shared='b'.repeat(64);
    const caps=['node.management.v1','terminal.ssh'];
    const local={name:'Local',version:'0.8.10',platform:'linux',capabilities:caps};
    const remote={name:'Remote',version:'0.8.10',platform:'linux',capabilities:caps};
    const panel={local,csrf:'fixture',directory:[{id:endpoint,...remote},{id:shared,name:'Shared',platform:'linux',capabilities:caps}],
        storage_devices:[{id:'peer/'+endpoint,kind:'peer',connection:'pair-1'}],
        peers:[{endpoint,ssh_user:'alice',result:{node:remote,route:'direct'},last_checked:new Date().toISOString()}]};
    const calls=[];
    let failNetwork=false, remoteInstallGate;
    window.confirm=()=>true;
    const usage={upload:{today:1024,bytes:4096,day_remaining:null,remaining:null,speed:0},
                 download:{today:2048,bytes:8192,day_remaining:null,remaining:null,speed:0}};
    let policy={zone:'UTC+08:00',reset:'00:00',upload_limit:null,download_limit:null,upload_day_limit:null,download_day_limit:null,upload_rate:null,download_rate:null};
    window.fetch=async(url,options={})=>{
        let value=panel;
        if(options.body){
            const p=JSON.parse(options.body);
            check(options.headers['X-Workbench-Node']==='fixture','Lost CSRF');
            if(p.action==='storage-cloud-summary')value={remotes:[]};
            else if(p.action==='check') {
                check(p.endpoint===endpoint,'Rechecked an unrelated device');
                value={accepted:true};
            }
            else if(p.action==='refresh')value={accepted:true};
            else if(p.action==='node-manage'){
                calls.push(p);
                check([endpoint,'local'].includes(p.endpoint),'Unpaired target used');
                if(p.endpoint!== 'local' && p.connection!==panel.storage_devices[0].connection)
                    return new Response(JSON.stringify({error:'设备配对已变化'}),{status:409});
                const target=p.endpoint===endpoint?remote:local;
                value={accepted:true};
                if(p.operation==='status')value={...target,custom_name:target.name,owner:'alice',running:true,update:{phase:'available',latest:'0.8.11'}};
                if(p.operation==='rename')target.name=p.params.name;
                if(p.operation==='update-install' && p.endpoint===endpoint)await remoteInstallGate;
                if(p.operation==='cloud-summary')value={remotes:['drive','archive'].map(name=>({name,policy,usage,history:[]}))};
                if(p.operation==='cloud-capacity' && p.params.remote==='archive')
                    return new Response(JSON.stringify({error:'无法读取容量'}),{status:503});
                if(p.operation==='cloud-capacity')value={quota:{total:4096,used:1024,free:3072}};
                if(p.operation==='cloud-policy')policy=p.params.policy;
                if(p.operation==='agent-info')value={agents:[{id:'codex',installed:true,version:'codex 1.0',ready:true,skill:true,job:{phase:'idle'}}]};
                if(p.operation==='process-list')value={total:1,protected_pid:99,cpu_note:'test',processes:[{pid:42,name:'worker',cpu:3,memory:1024,identity:'fixture-process'}]};
                if(p.operation==='power-info')value={supported:['reboot'],job:{phase:'idle'}};
                if(p.operation==='network'){
                    if(failNetwork)return new Response(JSON.stringify({error:'无法读取网络'}),{status:503});
                    value={hostname:'server',interfaces:'eth0',peers:[],transfers:[]};
                }
                if(p.operation==='config')value={peers:[{endpoint:shared,name:'Inner',ssh_user:'bob',
                    connection:'remote-pair-1'}],port:22,running:true};
                if(p.operation==='environment')value={platform:'Linux',arch:'x86_64',tools:[{name:'git',installed:true,version:'git 2.56'}]};
                if(p.operation==='logs')value={text:'remote log'};
                if(p.operation==='transfer-list')value={jobs:[]};
            }else throw Error('Unexpected '+p.action);
        }
        return new Response(JSON.stringify(value));
    };
    await new Promise(resolve=>document.addEventListener('DOMContentLoaded',resolve,{once:true}));
    await until(()=>$id('workspace-tabs').textContent.includes('设备')&&!$id('add-peer').disabled,'No node panel');
    click($id('workspace-tabs'),'设备');
    const choose=name=>[...$id('devices').querySelectorAll('.device-button')].find(b=>b.querySelector('.device-label').textContent===name).click();
    choose('Shared');check($id('manage-device').disabled,'Shared-only device got management');
    choose('Remote');check(!$id('manage-device').disabled,'Paired remote lacks management');
    $id('manage-device').click();
    const dialog=$id('management-dialog'),body=$id('management-body'),tabs=$id('management-tabs');
    await until(()=>!body.inert&&body.querySelector('[aria-label="共享名称"]'),'No remote status');
    remote.copying=true;
    click(dialog,'刷新当前页');
    await until(()=>!body.inert&&body.textContent.includes('文件复制尚未结束'),'Copy interlock not shown');
    const buttonNamed=name=>[...body.querySelectorAll('button')].find(b=>b.textContent===name);
    check(buttonNamed('重启 Wevia').disabled && buttonNamed('安装 0.8.11').disabled &&
        !buttonNamed('检查更新').disabled,'Copy must block install and restart while still allowing a version check');
    remote.copying=false;
    click(dialog,'刷新当前页');
    await until(()=>!body.inert&&!buttonNamed('重启 Wevia').disabled,'Restart did not unlock');
    body.querySelector('[aria-label="共享名称"]').value='Renamed';
    click(body,'保存名称');
    await until(()=>remote.name==='Renamed'&&body.textContent.includes('Renamed')&&!body.inert,'Remote rename not displayed');
    check(local.name==='Local','Renamed the controller instead of the remote');
    const tab=async(name,text)=>{await until(()=>!body.inert,'Prior operation did not finish');click(tabs,name);await until(()=>!body.inert&&body.textContent.includes(text),'Missing '+name);};
    await tab('云盘','3 KiB');
    body.querySelector('[aria-label="上传 日额度 GiB"]').value='2';
    click(body,'保存限制');
    await until(()=>!body.inert&&policy.upload_day_limit===2*2**30,'Cloud policy not sent');
    await until(()=>body.querySelector('[aria-label="上传 日额度 GiB"]')?.value==='2','Cloud policy not displayed');
    const cloud=body.querySelector('select');
    cloud.value='archive';cloud.dispatchEvent(new Event('change'));
    await until(()=>!body.inert&&body.textContent.includes('无法读取容量'),'Missing capacity error');
    click(body,'保存限制');
    await until(()=>!body.inert&&calls.some(p=>p.operation==='cloud-policy'&&p.params.remote==='archive'),
                'Cloud policy escaped the selected remote on a capacity error');
    await tab('Agent','codex 1.0');
    await tab('进程','worker');click(body,'结束');
    await until(()=>!body.inert&&calls.some(p=>p.operation==='process-terminate'),'Process operation missing');
    await tab('电源','重启设备');click(body,'重启设备');
    await until(()=>!body.inert&&calls.some(p=>p.operation==='power-action'),'Power operation missing');
    failNetwork=true;click(tabs,'网络');
    await until(()=>!body.inert&&$id('management-message').textContent.includes('无法读取网络'),'Network error not shown');
    check(!body.textContent.includes('重启设备'),'Power controls remained active on the failed network tab');
    failNetwork=false;click(dialog,'刷新当前页');
    await until(()=>!body.inert&&body.textContent.includes('eth0'),'Network retry failed');
    await tab('节点配置','保存配对');
    click(body,'编辑');click(body,'保存配对');
    await until(()=>!body.inert&&calls.some(p=>p.operation==='pair-save'&&p.params.peer===shared&&
        p.params.connection==='remote-pair-1'),'Edited pairing lost its target-side identity');
    click(body,'取消配对 Inner');
    await until(()=>!body.inert&&calls.some(p=>p.operation==='pair-forget'&&
        p.params.connection==='remote-pair-1'),'Removed pairing lost its target-side identity');
    body.querySelector('[aria-label="目标节点 ID"]').value='c'.repeat(64);
    body.querySelector('[aria-label="目标 SSH 账户"]').value='carol';
    click(body,'保存配对');
    await until(()=>!body.inert&&calls.some(p=>p.operation==='pair-save'&&p.params.peer==='c'.repeat(64)&&
        p.params.connection===null),'New pairing failed to require an absent entry');
    await tab('运行环境','git 2.56');
    await tab('日志','remote log');
    check(calls.every(p=>p.endpoint===endpoint),'Management escaped its selected node');
    const stop=calls.find(p=>p.operation==='process-terminate');
    check(stop.params.pid===42&&stop.params.identity==='fixture-process','Lost process identity');
    panel.storage_devices[0].connection='pair-2';
    await load();
    click(dialog,'刷新当前页');
    await until(()=>!body.inert&&$id('management-message').textContent.includes('设备配对已变化'),'Dialog silently rebound to a changed pairing');
    check(calls.at(-1).connection==='pair-1','Dialog lost original pairing identity');
    dialog.close();
    click($id('workspace-tabs'),'总览');$id('manage-batch').click();
    check(body.querySelectorAll('input[type=checkbox]').length===2,'Batch must contain local and paired target only');
    click(body,'全选');click(body,'批量检查更新');
    // The browser can deliver the previous close event while these reads are pending.
    dialog.dispatchEvent(new Event('close'));
    await until(()=>!body.inert&&calls.filter(p=>p.operation==='update-check').length===2,'Batch update did not route both targets');
    check(new Set(calls.filter(p=>p.operation==='update-check').map(p=>p.endpoint)).size===2,'Batch duplicated a target');
    let acknowledge;
    remoteInstallGate=new Promise(resolve=>{acknowledge=resolve;});
    click(body,'批量安装可用更新');
    await until(()=>calls.some(p=>p.endpoint===endpoint&&p.operation==='update-install'),'Remote install not submitted');
    check(!calls.some(p=>p.endpoint==='local'&&p.operation==='update-install'),'Controller updated before remote dispatch returned');
    acknowledge();
    await until(()=>!body.inert&&calls.some(p=>p.endpoint==='local'&&p.operation==='update-install'),'Controller update missing');
}

function browserCheck(t, file, exercise, claude = false, narrow = false) {
    const bins = process.env.CHROME_BIN ? [process.env.CHROME_BIN] : ['google-chrome','chromium','chromium-browser'];
    const chrome = bins.find(bin => spawnSync(bin,['--version'],{encoding:'utf8'}).status === 0);
    assert.ok(chrome, 'Chrome or Chromium required');
    const dir = fs.mkdtempSync(path.join(os.tmpdir(),'wevia-console-ui-'));
    t.after(()=>fs.rmSync(dir,{recursive:true,force:true}));
    const root = path.resolve(__dirname,'..');
    let html = fs.readFileSync(path.join(root,file),'utf8').replace(/(href|src)="\/(?:assets\/)?([^"/]+)"/g,
        (_,attr,name)=>attr+'="'+pathToFileURL(path.join(root,name==='markdown-it.min.js'?'vendor/'+name:name)).href+'"');
    if (claude) html = html.replace('<body>','<body class="wevia-node-claude" data-native-history="available" data-native-rename="available" data-native-fork="available" data-execution-device="执行设备测试">');
    const harness = '<script>const testErrors=[];window.addEventListener("error",e=>testErrors.push(e.message||"asset error"));window.addEventListener("unhandledrejection",e=>testErrors.push(String(e.reason)));function report(value){document.body.textContent=value;if(parent!==window)parent.postMessage(value,"*");}('+exercise.toString()+')().then(()=>report(testErrors.length?"CONSOLE_FAIL "+testErrors.join(";"):"CONSOLE_PASS"),e=>report("CONSOLE_FAIL "+e.stack+" "+testErrors.join(";")));</script>';
    let page = path.join(dir,'index.html');
    fs.writeFileSync(page,html.replace('<head>','<head>'+harness));
    if (narrow) {
        const child = pathToFileURL(page).href;
        page = path.join(dir,'viewport.html');
        // Headless Chrome enforces a minimum outer window width. An iframe
        // gives the actual application a measured 360px layout viewport.
        fs.writeFileSync(page, '<!doctype html><body><iframe id="viewport" width="360" height="860" style="border:0" src="'+child+'"></iframe><script>addEventListener("message",e=>{if(e.source===document.getElementById("viewport").contentWindow)document.body.textContent=e.data;});</script></body>');
    }
    const {stdout,stderr,status,error} = spawnSync(chrome,['--headless','--no-sandbox','--disable-gpu','--disable-dev-shm-usage',
        '--window-size=1440,960','--user-data-dir='+path.join(dir,'profile'),'--virtual-time-budget=14000','--dump-dom',pathToFileURL(page).href],
        {encoding:'utf8',timeout:35000});
    assert.ifError(error);assert.equal(status,0,stderr);
    assert.match(stdout.slice(stdout.lastIndexOf('<body')), /CONSOLE_PASS<\/body>/);
}
test('unified node workspace keeps existing operations and selected terminal identity', t=>browserCheck(t,'nodes.html',exerciseNode));
test('Claude workspace moves existing controls and live metric elements without duplicating actions', t=>browserCheck(t,'dashboard.html',exerciseClaude,true));
test('unified node tables and operations fit a 360px viewport with the rail open', t=>browserCheck(t,'nodes.html',exerciseNode,false,true));

test('remote management keeps the selected device and routes batch updates independently', t=>browserCheck(t,'nodes.html',exerciseManagement));

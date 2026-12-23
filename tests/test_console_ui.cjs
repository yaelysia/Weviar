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
        mesh: {domain:'mesh',members:[{endpoint:peerId,incarnation:'v1',name:'Server',ssh_user:'ubuntu',applied:true}],migration_pending:[]},
        custom_name: 'Desk', update: {phase: 'available', latest: '0.8.8'}, agent_skills: ['codex'],
        claude_discovery: {label: 'Claude Code 可用', message: 'fixture'}};
    const calls = [];
    let sessions = [{id: sessionId, pid: 24831, attached: false}];
    let listMode = 'deferred', finishFirstList, copied, opened, launchCommand = '';
    let failReads = false, holdRead = false, rejectRead, eventStream;
    let rejectLoginChange = false;
    window.EventSource = class {
        constructor() { this.handlers = {}; eventStream = this; }
        addEventListener(name, handler) { this.handlers[name] = handler; }
        send(name, value) { this.handlers[name]({data: JSON.stringify(value)}); }
        close() {}
    };
    const narrow = window.innerWidth < 500;
    const confirmAction = () => {
        check($id('confirm-dialog').open, 'missing action confirmation');
        $id('confirm-accept').click();
    };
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
        if (!options.body && holdRead) await new Promise((resolve, reject) => { rejectRead = reject; });
        if (!options.body && failReads) throw new TypeError('synthetic connection loss');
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
            else if (p.action === 'terminal-shells') value = {wsl_distributions:['Ubuntu','Debian'], persistent_wsl:true};
            else if (p.action === 'claude-open') value = {url: 'http://127.0.0.1:18776/'};
            else if (p.action === 'mesh-retire') { check(p.incarnation === 'v1' && p.endpoint === peerId, 'wrong retirement subject'); }
            else if (p.action === 'check') value = {accepted: true};
            else if (p.action === 'set-autostart') {
                check(Object.keys(p).length === 2 && typeof p.enabled === 'boolean', 'unexpected startup parameters');
                if (rejectLoginChange) return new Response(JSON.stringify({error:'启动项未保存'}), {status:400});
                panel.autostart = {enabled:p.enabled};
            }
            else if (p.action === 'exit-node') return new Response(JSON.stringify({error: '正在安装更新'}), {status: 400});
            else if (p.action === 'terminal-new') {
                const session = {id: secondId, pid: 25001, attached: false, wsl_distribution:p.wsl_distribution};
                sessions = [session, ...sessions]; value = {session};
            } else if (p.action === 'terminal-attach') value = {launched: false, ssh_command: 'ssh -F fixture peer attach ' + p.session_id};
            else if (p.action === 'terminal-close') sessions = sessions.filter(s => s.id !== p.session_id);
            else if (p.action === 'rename-node') { local.name = p.name; panel.custom_name = p.name; }
            else if (p.action !== 'refresh' && p.action !== 'recheck') throw Error('unexpected action ' + p.action);
        }
        return new Response(JSON.stringify(value));
    };
    await new Promise(resolve => document.addEventListener('DOMContentLoaded', resolve, {once:true}));
    await until(() => !$id('mesh-settings').disabled, 'node snapshot not rendered');
    const nav = $id('workspace-tabs');
    check([...nav.children].slice(0,5).map(row=>row.dataset.key).join(',')==='devices,projects,agents,storage,messages'
        && !nav.querySelector('[data-key=settings],[data-key=cloud],[data-key=overview]'),'一级导航分组错误');
    check(!$id('overview-view').hidden && $id('device-view').hidden, 'overview is not a separate initial workspace');
    const phone = {endpoint:sharedId, name:'手机', native_access:{protocol:1}, ssh_user:null,
        last_checked:new Date().toISOString(), result:null, error:'tls handshake eof'};
    const mobile = {...panel, directory:panel.directory.slice(0,1),peers:[peer,phone],
        mesh:{...panel.mesh,members:[...panel.mesh.members,{endpoint:sharedId,incarnation:'p1',name:'手机'}]}};
    eventStream.send('snapshot',mobile);
    check($id('overview-warning').hidden && [...$id('overview-view').querySelectorAll('tr')].some(row =>
        row.textContent.includes('手机') && row.textContent.includes('探测')), '手机离线应仅保留设备行及探测入口');
    selectDevice(sharedId);
    const phonePage = $id('device-view');
    check(!$id('phone-main').hidden && $id('device-terminal').hidden && $id('phone-storage').disabled &&
        !phonePage.innerText.includes('SSH'), '未取得快照的手机误用了电脑布局');
    const reported = {platform:'android',device:{manufacturer:'示例',model:'Model A',os_version:'14',api_level:34},
        sampled_at_ms:Date.now(),battery:{percent:0,charging:false},network:{available:true,transports:['wifi','vpn'],validated:true},
        screen:{display_state:3,interactive:false,locked:true,physical_width_px:1080,physical_height_px:2400},
        capabilities:['android.screen.inspect','content.receive']};
    const capacity = {sampled_at:1,disks:[{scope:'internal_data',path:'/data',total:2147483648,available:1073741824,used:1073741824}]};
    eventStream.send('snapshot',{...mobile,peers:[peer,{...phone,connection:'p',result:{node:reported,resources:capacity,route:'native'}}],
        storage_devices:[{id:'peer/'+sharedId,object_storage:true,connection:'p'}]});
    check(['Model A','Android 14','0%','未充电','Wi-Fi + VPN','息屏显示','已锁定','1 GiB'].every(v=>phonePage.innerText.includes(v)),
        '手机状态、锁屏或容量缺失');
    check(!$id('phone-storage').disabled && !$id('phone-control').hidden && $id('phone-resource-time').textContent.includes('上次记录') &&
        !/SSH|显存|处理器|挂载卷|\/data|节点管理/.test(phonePage.innerText), '手机页面残留桌面操作或资源时间错误');
    check(phonePage.scrollWidth <= phonePage.clientWidth+1 && $id('phone-main').scrollWidth <= $id('phone-main').clientWidth+1,
        '手机详情横向溢出');
    eventStream.send('snapshot',{...mobile,peers:[peer,{...phone,last_node:reported,last_resources:capacity}]});
    check($id('phone-status-time').textContent.includes('上次记录') && $id('phone-control').disabled &&
        $id('phone-storage').disabled && $id('device-terminal').hidden, '离线手机误报实时状态或保留旧连接');
    activate(OVERVIEW);
    eventStream.send('snapshot',{...mobile,peers:[{...peer,result:null,error:'desktop failure'},
        {...phone,last_node:{platform:'android'},native_access:null}]});
    check(!$id('overview-warning').hidden && $id('overview-issues').textContent.includes('desktop failure') &&
        !$id('overview-issues').textContent.includes('tls handshake eof'), '手机离线不应盖过电脑故障');
    eventStream.send('snapshot',{...mobile,mesh:{...mobile.mesh,migration_errors:{[sharedId]:'迁移异常'}}});
    check(!$id('overview-warning').hidden && $id('overview-issues').textContent.includes('迁移异常'), '不应隐藏手机授权异常');
    const proof = {...peer, last_checked:'2000-01-01T00:00:00Z', result:null,
        confirmed_at:new Date().toISOString(), confirmed_via:'messages', last_resources:{sampled_at:1}};
    eventStream.send('snapshot', {...panel, peers:[proof]});
    check($id('overview-view').textContent.includes('消息可用'), '近期认证成功被旧探测覆盖');
    const deviceRow = [...$id('overview-view').querySelectorAll('tr')].find(row => row.textContent.includes('消息可用'));
    check(deviceRow?.classList.contains('stale-row') && !deviceRow.textContent.includes('直连'), '过期资源或路径被当成当前采样');
    eventStream.send('snapshot', {...panel, peers:[{...proof,confirmed_at:'2000-01-01T00:00:00Z'}]});
    check(!$id('overview-view').textContent.includes('消息可用'), '过期业务响应仍被当成在线');
    eventStream.send('snapshot', panel);
    failReads = true;
    await load();
    check($id('current-device').dataset.tone === 'error' && $id('summary').textContent.includes('连接中断'), 'failed read did not indicate disconnection');
    clickText(nav, '设备');
    check($id('current-device').dataset.tone === 'error' && $id('summary').textContent.includes('连接中断'), 'navigation presented stale data as a live connection');
    failReads = false;
    eventStream.send('patch', {local_resources: {sampled_at: Date.now() / 1000}});
    check($id('current-device').dataset.tone === 'good' && $id('summary').textContent.includes('已连接织域') && $id('api-error').hidden,
        'resource-only push did not restore the connection indicator');
    holdRead = true;
    const delayedRead = load();
    await until(() => rejectRead, 'delayed read was not started');
    eventStream.send('patch', {local_resources: {sampled_at: Date.now() / 1000}});
    holdRead = false;
    rejectRead(new TypeError('superseded read failed'));
    await delayedRead;
    check($id('current-device').dataset.tone === 'good' && $id('api-error').hidden, 'older read failure overrode a newer live update');
    const theme = mode => $id('theme-mode-seg').querySelector('[data-mode="' + mode + '"]');
    theme('dark').click();
    check(document.documentElement.dataset.theme === 'dark' && theme('dark').getAttribute('aria-pressed') === 'true'
        && getComputedStyle($id('node-footer')).backgroundColor === 'rgb(13, 18, 25)', 'dark chrome did not use the theme palette');
    check(localStorage.getItem('weviar.console.theme') === 'dark', 'theme preference lost');
    theme('system').click();
    check($id('footer-theme').textContent.includes('跟随系统'), 'system theme indicator missing');
    document.body.dispatchEvent(new KeyboardEvent('keydown', {key:'k', ctrlKey:true, bubbles:true}));
    check($id('command-dialog').open, 'keyboard command panel did not open');
    const query = $id('command-query');
    query.value = 'Server';
    query.dispatchEvent(new Event('input'));
    check($id('command-list').children.length === 1, 'search included an unrelated target');
    query.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', bubbles:true}));
    check(!$id('command-dialog').open && $id('device-title').textContent === 'Server', 'command did not select the matching peer');
    $id('node-name').dispatchEvent(new KeyboardEvent('keydown', {key:'/', bubbles:true}));
    check(!$id('command-dialog').open, 'slash shortcut intercepted text entry');
    const deviceTab = [...nav.querySelectorAll('button')].find(item => item.textContent.trim() === '设备');
    deviceTab.focus(); deviceTab.click();
    check(deviceTab.isConnected && document.activeElement === deviceTab, 'workspace navigation discarded keyboard focus');
    const topRect = nav.getBoundingClientRect();
    check(topRect.top === 0 && topRect.height === 50, 'global navigation is not in the 50px header');
    check($id('node-toolbar').getBoundingClientRect().height === 46, 'tool row does not match storage height');
    check($id('devices').querySelectorAll('.device-group').length === 2, 'expected local and mesh members');
    const device = name => [...$id('devices').querySelectorAll('.device-button')].find(row => row.querySelector('.device-label').textContent === name);
    check(!device('Shared only'), 'untrusted directory row offered as a member');
    const serverButton = device('Server');
    serverButton.focus(); serverButton.click();
    check(serverButton.isConnected && document.activeElement === serverButton, 'device selection discarded keyboard focus');
    check($id('device-facts').textContent.includes('ubuntu') && $id('device-facts').textContent.includes('Iroh IP 直连'), 'missing actual connection fields');
    $id('node-details-toggle').click();
    check($id('connection-details').hidden, 'details did not collapse');
    $id('node-details-toggle').click();
    check(!$id('connection-details').hidden, 'details did not return');
    const sidebar = document.querySelector('.workspace-content>.sidebar');
    check(narrow ? sidebar.getBoundingClientRect().width > 0 && sidebar.getBoundingClientRect().width < 170
        : Math.round(sidebar.getBoundingClientRect().width) === 256, 'rail differs from storage width');
    if (window.parent !== window) check(innerWidth === 360, 'narrow regression did not run at 360px');
    check($id('node-rail-toggle').querySelector('.ui-icon').getBoundingClientRect().width <= 20, 'rail toggle icon was expanded as a sidebar');
    $id('node-rail-toggle').click();
    await until(() => sidebar.getBoundingClientRect().width === 0, 'rail toggle did not hide navigation');
    $id('node-rail-toggle').click();
    $id('local-settings').click();
    check(!$id('setting-ssh').hidden && $id('setting-name').hidden && $id('devices').hidden, 'settings categories not isolated');
    const category = name => [...$id('settings-nav').querySelectorAll('button')].find(row => row.textContent.trim() === name);
    const nameCategory = category('设备名称');
    nameCategory.focus(); nameCategory.click();
    check(nameCategory.isConnected && document.activeElement === nameCategory, 'settings selection discarded keyboard focus');
    $id('node-name').value = 'Desk renamed';
    category('SSH 接入').click();
    check($id('local-port').disabled && !$id('disable').hidden, 'SSH settings lost backend state');
    category('设备名称').click();
    check($id('node-name').value === 'Desk renamed', 'switching categories discarded a draft');
    $id('name-form').requestSubmit();
    await until(() => local.name === 'Desk renamed' && !$id('save-name').disabled, 'rename not accepted');
    check(calls.some(p => p.action === 'rename-node' && p.name === 'Desk renamed'), 'rename changed its API');
    category('织域成员').click();
    const memberRow = $id('members').querySelector('.member-row');
    check(memberRow && memberRow.querySelector('.member-name').textContent.includes('Server')
        && memberRow.querySelector('.member-account').textContent === 'ubuntu'
        && memberRow.querySelector('.member-state').textContent.includes('在线'), 'missing member status');
    checkTableFits($id('members'), '.member-row');
    check(!$id('mesh-leave').hidden && $id('mesh-enroll').hidden, 'wrong membership lifecycle');
    clickText(memberRow, '退役');
    confirmAction();
    await until(() => calls.some(p => p.action === 'mesh-retire') && !operation, 'retirement not submitted');
    $id('local-settings').click();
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
    check(!$id('workspace-tabs').querySelector('[data-key="claude:local"]'), 'Claude console created a redundant workspace tab');
    $id('local-settings').click();
    check(!category('启动与服务'), 'older node presented an unsupported startup toggle');
    panel.autostart = {enabled:false};
    eventStream.send('patch', {autostart:panel.autostart});
    category('启动与服务').click();
    const toggle = $id('autostart-toggle');
    check(toggle.offsetWidth > 0 && !toggle.disabled && toggle.getAttribute('aria-checked') === 'false', 'missing login switch');
    check(toggle.getBoundingClientRect().right <= innerWidth && $id('setting-startup').contains($id('local-service')),
        'startup switch clipped or service actions split');
    toggle.click();toggle.click();
    await until(()=>!operation && toggle.getAttribute('aria-checked') === 'true','enable did not persist');
    check(calls.filter(p=>p.action==='set-autostart').length===1, 'repeat click toggled twice');
    category('设备名称').click();await load();category('启动与服务').click();
    check($id('autostart-state').textContent==='已开启','server state lost on refresh');
    rejectLoginChange=true;
    toggle.click();
    await until(()=>!operation && $id('toast-stack').textContent.includes('启动项未保存'),'startup write failure not shown');
    check(toggle.getAttribute('aria-checked')==='true','failed write showed false success');
    rejectLoginChange=false;
    panel.autostart = {enabled:true,message:'请登记原启动器'};
    eventStream.send('patch',{autostart:panel.autostart});
    check(!toggle.disabled && !$id('autostart-message').hidden,'stale entry cannot be disabled');
    toggle.click();
    await until(()=>!operation && toggle.getAttribute('aria-checked')==='false','login switch did not turn off');
    check(!calls.some(p=>p.action==='exit-node'),'disabling startup stopped current node');
    eventStream.send('patch',{autostart:{enabled:false,message:'请登记原启动器'}});
    check(toggle.disabled,'unregistered launcher enabled');
    panel.autostart=null;
    eventStream.send('patch',{autostart:null});
    category('织域更新').click();
    check(!$id('wevia-update-install').hidden && $id('wevia-installed-version').textContent.includes('0.8.7'), 'update controls lost');
    check(!$id('local-service').hidden && $id('local-service').textContent.includes('独立持久会话')
        && $id('setting-updates').textContent.includes('安装更新与文件复制互斥'), 'service/update explanation missing');
    $id('exit-node-service').click();
    confirmAction();
    await until(() => calls.some(p => p.action === 'exit-node') && !operation, 'service exit did not use original API');
    check($id('toast-stack').textContent.includes('正在安装更新') && !$id('node-workspace').hidden, 'failed exit did not preserve panel or explain failure');
    await load();
    check($id('toast-stack').textContent.includes('正在安装更新'), 'snapshot refresh swallowed the operation error');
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
    confirmAction();
    await until(() => !$id('work-sessions').textContent.includes('25001') && !operation, 'close did not remove the selected session');
    check(calls.some(p => p.action === 'terminal-close' && p.session_id === secondId), 'closed the wrong session');
    peer.result.node.platform = 'windows';
    peer.result.node.capabilities = [...caps, 'terminal.wsl.v1'];
    await load();
    const shellDialog = $id('terminal-shell-dialog'), shellSelect = $id('terminal-shell-select');
    clickText($id('work-actions'), '新建终端');
    await until(() => shellDialog.open, 'WSL choice missing for persistent terminal');
    check(shellSelect.value === '' && [...shellSelect.options].map(o => o.value).join(',') === ',Ubuntu,Debian', 'terminal picker did not offer native and both WSL choices');
    shellSelect.value = 'Debian';
    clickText(shellDialog, '打开');
    await until(() => !operation && $id('work-sessions').textContent.includes('WSL Debian'), 'new WSL session missing from list');
    check(calls.some(p => p.action === 'terminal-new' && p.endpoint === peerId && p.wsl_distribution === 'Debian'), 'persistent launch lost chosen distro');
    device('Server').click();
    clickText($id('capabilities'), '打开终端');
    await until(() => shellDialog.open, 'WSL choice missing for SSH terminal');
    shellSelect.value = 'Ubuntu';
    clickText(shellDialog, '打开');
    await until(() => !operation && calls.some(p => p.action === 'terminal' && p.wsl_distribution === 'Ubuntu'), 'SSH launch lost chosen distro');
    const terminalCount = calls.filter(p => p.action === 'terminal').length;
    $id('work-terminal-open').click();
    await until(() => shellDialog.open, 'terminal picker did not reopen');
    clickText(shellDialog, '打开');
    await until(() => !operation && calls.filter(p => p.action === 'terminal').length === terminalCount + 1, 'native choice did not open');
    check(calls.filter(p => p.action === 'terminal').at(-1).wsl_distribution === undefined, 'native choice carried a WSL distro');
    check(nav.getBoundingClientRect().top === topRect.top && nav.getBoundingClientRect().height === topRect.height, 'work view moved the header');
    check(new Set([...document.querySelectorAll('[id]')].map(el=>el.id)).size === document.querySelectorAll('[id]').length, 'duplicate control IDs');
}

async function exerciseClaudeOwnership(){
    const check=(ok,why)=>{if(!ok)throw Error(why)};
    const type=text=>{editor.value=text;editor.dispatchEvent(new Event('input'))};
    const until=async fn=>{
        for(let i=0;i<160;i++){if(fn())return;await new Promise(r=>setTimeout(r,10))}
        throw Error('等待超时 '+fn);
    };
    let releaseOpen,releaseSend,releaseSettings,history=[],partial=false;
    const writes=[],requests=[];
    window.fetch=async (url,options={})=>{
        const path=new URL(url,'https://fixture.invalid').pathname,body=JSON.parse(options.body||'{}');
        requests.push([String(url),body]);
        let data={};
        if(path==='/api/projects')data={projects:['A','B'].map(id=>({id,name:id,workspace:'/'+id})),selected:'A'};
        if(path==='/api/sessions'||path==='/api/cc-running')data={sessions:[]};
        if(path==='/api/cc-notifications')data={reviews:[],listening:0,pending:0,count:0,expired_at:'2025-01-01T00:00:00Z'};
        if(path==='/api/settings'){
            await new Promise(r=>releaseSettings=r);
            data={config:{quota_resume_prompt:'仅供 A'},revision:'a1'};
        }
        if(path==='/api/cc-open'){
            if(body.session==='delayed')await new Promise(r=>releaseOpen=r);
            if(body.session==='failed')throw Error('模拟连接失败');
            data={terminal:'pty-'+body.id,session:body.session,project:body.id};
        }
        if(path==='/api/cc-messages')data={source:'log',before:0,after:10,messages:history};
        if(body.action==='screen')data={screen:'',revision:1,rows:24,cols:80,status:'idle',prompt_ready:true};
        if(body.action==='message'){
            writes.push(body);
            if(!partial)await new Promise(r=>releaseSend=r);
            data=partial?{accepted:false,partial:true}:{accepted:true,cursor:{source:'log',after:2}};
        }
        return {ok:true,json:async()=>data};
    };
    await new Promise(resolve=>addEventListener('load',resolve,{once:true}));
    await until(()=>project==='A');
    await upload([new File(['test'],'selected.txt')]);
    check($('error').textContent.includes('先打开会话'),'无会话上传未提示');
    $('settings-open').click();await until(()=>releaseSettings);
    const opening=openSession('delayed',false,'B',{project:'B',terminal:'pty-B'});
    await until(()=>releaseOpen);
    releaseSettings();
    type('针对 B');await sendChat();
    check(editor.disabled&&$('send-button').disabled&&!writes.length,'连接时写到了旧项目');
    releaseOpen();await opening;
    await until(()=>chat?.ready);
    check(project==='B'&&!$('quota-settings').open&&!settingsTarget,'旧项目设置弹窗晚到');
    check($('github-summary').textContent.includes('已到期'),'过期监听不可见');
    await openSession('failed',false,'失败');
    type('失败草稿');await sendChat();
    check(!writes.length&&editor.value==='失败草稿'&&!opened,'连接失败后隐式新建');
    await openSession('first',false,'第一条');await until(()=>chat?.ready);
    type('/path/file.txt 请查看');
    const sending=sendChat();await until(()=>releaseSend);
    type('本机草稿甲');
    await openSession('second',false,'另一条');
    type('本机草稿乙');
    releaseSend();await sending;
    check(editor.value==='本机草稿乙','晚到响应修改了当前草稿');
    await openSession('first',false,'第一条');await until(()=>chat?.ready);
    check(chat.pending[0]?.cursor?.after===2&&editor.value==='本机草稿甲','切回后回执位置或草稿丢失');
    check(writes[0].id==='B'&&writes[0].session==='first'&&writes[0].terminal==='pty-B','实际投递目标错误');
    let blob;
    URL.createObjectURL=b=>{blob=b;return 'blob:local'};
    HTMLAnchorElement.prototype.click=function(){};
    $('draft-export').click();await until(()=>blob);
    const payload=JSON.parse(await blob.text());
    check(payload.text===editor.value&&payload.pending.length===1,'导出内容缺失');
    for(const invalid of [{...payload,session:'other'},{...payload,text:'替换内容'}]){
        let rejected=false;
        try{importDraft(invalid)}catch{rejected=true}
        check(rejected&&editor.value==='本机草稿甲','跨会话导入或覆盖');
    }
    type('');chat.pending=[];savePending(chat);
    const dt=new DataTransfer();dt.items.add(new File([blob],'draft.json'));
    $('draft-file').files=dt.files;$('draft-file').dispatchEvent(new Event('change'));
    await until(()=>editor.value==='本机草稿甲');
    check(writes.length===1&&!JSON.stringify(requests).includes('本机草稿'),'导入触发上传或重发');
    type(writes[0].text);releaseSend=null;
    const repeat=sendChat();await until(()=>releaseSend);
    history=[{kind:'user',id:'u:0',native_uuid:'u',position:3,text:writes[0].text},
        {kind:'assistant',id:'bad',text:'<b>降级为纯文本</b>'}];
    const render=markdown.render;markdown.render=()=>{throw Error('模拟单条渲染异常')};
    await readChat();markdown.render=render;
    releaseSend();await repeat;
    check(chat.pending.length===1,'同一原生 UUID 确认了两条输入');
    check($('messages').querySelector('.render-fallback')?.textContent===history[1].text,'未安全回退为纯文本');
    partial=true;type('长消息');await sendChat();
    check(editor.value==='长消息'&&!panel.inert&&$('send-state').textContent.includes('部分输入'),'分块失败未保留原文并提示');
    check(requests.filter(([u])=>u==='/api/cc-open').every(([,b])=>!b.new),'出现隐式新建');
}

async function exerciseClaudeReload(){
    const restored=sessionStorage.getItem('reload-check');
    let sends=0;
    window.fetch=async (url,options={})=>{
        const body=options.body?JSON.parse(options.body):{};
        const path=new URL(url,'https://fixture.invalid').pathname;
        let data={};
        if(path==='/api/projects')data={projects:[{id:'active',name:'检查',workspace:'/fixture'}],selected:'active'};
        if(path==='/api/sessions'||path==='/api/cc-running')data={sessions:[]};
        if(path==='/api/cc-open')data={session:body.session,terminal:'pinned'};
        if(path==='/api/cc-messages'){
            const params=new URL(url,'https://fixture.invalid').searchParams;
            const earlier=params.get('source')==='parent@50/child'&&params.get('after')==='0';
            data=restored?{messages:earlier?[{id:'first',kind:'user',position:0,text:'首次发送'},
                {id:'receipt',kind:'user',position:100,text:'续接后已送达'}]:
                [{id:'reply',kind:'assistant',text:'最近的回复'}],source:'parent@50/child',before:120,after:200}:
                {messages:[],source:null,before:0,after:0};
        }
        if(body.action==='screen')data={rows:30,cols:100,revision:1,screen:'',prompt_ready:true,status:restored?'busy':'idle'};
        if(body.action==='message'){
            sends++;
            data={accepted:true,cursor:{source:null,after:0}};
        }
        return {ok:true,json:async()=>data};
    };
    await new Promise(resolve=>addEventListener('load',resolve,{once:true}));
    async function until(check){
        for(let n=0;n<120;n++){if(check())return;await new Promise(resolve=>setTimeout(resolve,10))}
        throw Error('刷新会话等待超时');
    }
    if(!restored){
        await until(()=>!$('new-session').disabled);
        $('new-session').click();
        await until(()=>chat?.ready);
        editor.value='被 Hook 拦住的消息';editor.dispatchEvent(new Event('input'));
        await sendChat();
        if(sends!==1||editor.value)throw Error('合成提交失败');
        editor.value='接着写的新草稿';editor.dispatchEvent(new Event('input'));
        const entries=JSON.parse(sessionStorage.getItem(chat.pendingKey));
        entries.push({text:'首次发送',cursor:{source:null,after:0}},{text:'续接后已送达',cursor:{source:'parent',after:45}});
        sessionStorage.setItem(chat.pendingKey,JSON.stringify(entries));
        sessionStorage.setItem('reload-check',chat.session);
        location.reload();
        await new Promise(()=>{});
    }
    await until(()=>chat?.ready&&chat.pending.length===1&&chat.busy);
    if($('pending').textContent.includes('续接后已送达'))throw Error('续接回执仍在待确认列表');
    if($('messages').childElementCount!==1||$('messages').querySelector('.body').textContent.trim()!=='最近的回复')
        throw Error('补查回执时把旧记录插入了最新一页');
    if(!$('terminal-status').textContent.includes('正在处理'))throw Error('未显示实际处理状态');
    if(chat.session!==restored||sends||editor.value!=='接着写的新草稿'||$('pending').hidden||
        !$('pending').textContent.includes('被 Hook 拦住的消息'))throw Error('刷新丢失待确认消息、覆盖新草稿或自动重发');
}

async function exerciseClaude() {
    const byId = id => document.getElementById(id);
    let registered = false, opened, holdWrite, failWrite=false, failOpen=true, reads=0;
    const writes=[], submissions=[];
    let menu=false, screenRevision=1, confirmed=false, moved=false;
    const existing='12345678-1234-4321-abcd-123456789012';
    const missed={event:'issues',repo:'test/repo',issue:{number:8},action:'opened',sequence:7,
        attempt:'try-one',delivery_id:'test-delivery',purpose:'测试通知'};
    let reviews=[missed],reviewCalls=[];
    window.fetch = async (url, options={}) => {
        const u = new URL(url, 'https://fixture.invalid');
        const body = options.body ? JSON.parse(options.body) : null;
        let data = {};
        if (u.pathname === '/api/project-folders') {
            const inside = u.searchParams.has('path');
            data = {path:inside?'/exec/项目甲':'/exec',parent:'/',roots:['/'],
                folders:inside?[]:[{name:'项目甲',path:'/exec/项目甲'}]};
        } else if (u.pathname === '/api/projects' && body) {
            if (body.workspace !== '/exec/项目甲') throw Error('提交了错误设备的路径');
            registered = true;data = {id:'fixture'};
        } else if (u.pathname === '/api/projects') {
            data = {projects:registered?[{id:'fixture',workspace:'/exec/项目甲',name:'项目甲'}]:[],selected:'fixture'};
            if(moved)data.projects.push({id:'new-path',workspace:'/exec/项目乙',name:'项目乙'});
        } else if (u.pathname === '/api/sessions') data = {sessions:[
            {session_id:existing,title:'持续监听 GitHub',cwd:'/exec/项目甲'},
            {session_id:'finished',title:'其他历史会话'}]};
        else if(u.pathname==='/api/cc-running')data={sessions:[
            {project:moved?'new-path':'fixture',session_id:existing,terminal:'fixture-pty',title:'持续监听 GitHub',cwd:'/exec/项目甲',status:'idle',cli_version:'2.1.300',cli_target:'2.1.301'}]};
        else if(u.pathname==='/api/cc-notifications'){
            const rows=u.searchParams.get('session')===existing?reviews:[];
            data={listening:2,count:rows.length,pending:0,reviews:rows};
        }
        else if(u.pathname==='/api/cc-terminal' && body.action==='review-notification'){
            reviewCalls.push(body);
            if(body.decision==='retry')reviews=[];
            data={status:reviews.length?'review':'unconfirmed'};
        }
        else if(u.pathname==='/api/cc-messages'){
            data={source:'fixture',before:0,after:2,messages:[
                {id:'1',kind:'user',text:'在本地编辑\n第二行',position:0},
                {id:'n1',kind:'notice',text:'上下文已压缩'},
                {id:'n2',kind:'notice',text:'后台任务失败'},
                {id:'n3',kind:'notice',text:'后台任务失败'},
                {id:'2',kind:'assistant',text:'**原生历史**\n\n<script>alert(1)<\/script>\n\n~~~sh\npwd\n~~~'},
                {id:'tool1',kind:'tool',text:'Read'},{id:'tool2',kind:'tool',text:'Bash'}
            ]};
            if(confirmed)data.messages.push({id:'3',kind:'user',text:'在本地编辑\n第二行',position:2});
        }
        else if (u.pathname === '/api/cc-open') {
            if(failOpen)throw Error('另一个 Claude 终端');
            opened=body;data={terminal:'fixture-pty',session:body.session,project:moved?'new-path':body.id};
        }
        else if (u.pathname === '/api/cc-terminal' && body.action==='screen') {
            reads++;data={revision:screenRevision,rows:30,cols:100,prompt_ready:!menu,
                screen:menu?'Select model · Enter to confirm':'Claude Code'};
        } else if(u.pathname==='/api/cc-terminal' && body.action==='message'){
            submissions.push(body);
            data={accepted:true,cursor:{source:'fixture',after:2}};
        } else if (u.pathname === '/api/cc-terminal' && body.action==='write') {
            writes.push(body);
            if(holdWrite)await holdWrite;
            if(failWrite)throw Error('fixture connection lost');
        }
        else if (u.pathname === '/api/cc-files') data=[];
        return {ok:true,json:async()=>data};
    };
    await new Promise(r=>addEventListener('load',r,{once:true}));
    async function until(fn,msg) {
        for(let i=0;i<100;i++){if(fn())return;await new Promise(r=>setTimeout(r,10));}
        throw Error(msg);
    }
    byId('add-project').click();
    await until(()=>byId('children').children.length,'执行端目录没有列出');
    byId('children').firstElementChild.click();
    await until(()=>byId('folder-path').textContent==='/exec/项目甲','进入目录失败');
    byId('choose-folder').click();
    await until(()=>registered && !byId('new-session').disabled,'登记失败');
    byId('new-session').click();
    await until(()=>byId('error').textContent.includes('另一个 Claude 终端'),'缺少占用提示');
    if(byId('terminal-status').textContent.includes('正在打开'))throw Error('打开失败后仍在等待');
    failOpen=false;
    byId('new-session').click();
    await until(()=>opened && !byId('attach').disabled,'新终端没有启动');
    if(!opened.session || !opened.new || opened.id!=='fixture')throw Error('启动参数错误');
    await until(()=>byId('running-sessions').textContent.includes('持续监听 GitHub'),'没有列出运行中的会话');
    if(!byId('running-sessions').textContent.includes('CLI 2.1.300 → 2.1.301 待切换'))throw Error('没有区分执行版本和安装版本');
    byId('running-sessions').querySelector('button').click();
    await until(()=>opened.session===existing&&!opened.new&&!byId('attach').disabled,'没有接回运行中的原会话');
    await until(()=>!byId('review-row').hidden,'遗漏待核对通知');
    if(byId('history').textContent.includes('持续监听 GitHub'))throw Error('运行中的会话在侧栏重复出现');
    byId('review-open').click();
    const reviewList=byId('review-list');
    if(!reviewList.textContent.includes('test/repo · Issue #8'))throw Error('无法识别待核对的事件');
    const reviewBtn=label=>[...reviewList.querySelectorAll('button')].find(b=>b.textContent===label);
    reviewBtn('重新核对').click();
    await until(()=>byId('review-results').textContent.includes('暂时没有')&&!reviewBtn('补发一次').disabled,'未重新核对回执');
    window.confirm=()=>false;
    reviewBtn('补发一次').click();
    await Promise.resolve();
    if(reviewCalls.length!==1)throw Error('未确认就补发');
    window.confirm=()=>true;
    reviewBtn('补发一次').click();
    await until(()=>byId('review-row').hidden,'已处理通知仍然显示');
    const retry=reviewCalls[1];
    if(retry.decision!=='retry'||retry.attempt!=='try-one'||retry.sequence!==7||retry.session!==existing||
        retry.terminal!=='fixture-pty'||retry.id!=='fixture')throw Error('补发请求没有锁定原事件和会话');
    byId('notification-dialog').close();
    byId('session-browser').click();
    const search=byId('session-search');
    search.value='GitHub';search.dispatchEvent(new Event('input'));
    if(byId('session-search-results').querySelectorAll('button').length!==1)throw Error('旧版会话历史搜索失效');
    byId('sessions-dialog').close();
    await until(()=>byId('messages').querySelector('.body strong')?.textContent==='原生历史','原生历史没有渲染');
    if(byId('messages').querySelectorAll('.native-notice').length!==2||
        byId('messages').querySelectorAll('.message.user').length!==1)throw Error('系统通知被重复展示或标成用户发言');
    if(byId('messages').querySelector('script')||!byId('native-panel').inert)throw Error('历史展示不安全，或默认展开了原生交互');
    if(!byId('messages').querySelector('.code-block .copy-button')||
        byId('messages').querySelectorAll('details.tool-group .tool').length!==2)throw Error('缺少复制代码或工具明细');
    if(byId('message-form').getBoundingClientRect().right>innerWidth||
        byId('send-button').getBoundingClientRect().bottom>innerHeight)throw Error('发送区域溢出');
    const editor=byId('message-input');
    editor.value='在本地编辑\n第二行';editor.dispatchEvent(new Event('input'));
    editor.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',isComposing:true}));
    editor.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',shiftKey:true}));
    await Promise.resolve();
    if(writes.length||submissions.length)throw Error('本地编辑或输入法确认触发终端按键');
    byId('send-button').click();
    await until(()=>!editor.value && submissions.length===1,'聊天提交失败');
    if(submissions[0].text!=='在本地编辑\n第二行'||submissions[0].session!==opened.session)throw Error('提交内容或会话错误');
    if(byId('pending').hidden || !sessionStorage.getItem('cc:pending:fixture:'+existing))throw Error('入队就清掉了待确认草稿');
    editor.value='另一条新草稿';editor.dispatchEvent(new Event('input'));
    byId('new-session').click();
    await until(()=>opened.session!==existing&&!byId('attach').disabled,'未切换到新会话');
    if(editor.value||!byId('pending').hidden)throw Error('其他会话看到了待确认消息');
    byId('running-sessions').querySelector('button').click();
    await until(()=>opened.session===existing&&!byId('attach').disabled&&byId('messages').childElementCount,'未能重新接回');
    if(editor.value!=='另一条新草稿'||byId('pending').hidden||submissions.length!==1)throw Error('旧同文消息误认回执，覆盖草稿或发生重发');
    editor.value='';editor.dispatchEvent(new Event('input'));
    byId('pending').querySelector('button').click();
    await until(()=>editor.value===submissions[0].text,'Hook 未确认的消息无法取回');
    if(submissions.length!==1)throw Error('取回自动重发');
    byId('send-button').click();
    await until(()=>!editor.value&&submissions.length===2,'取回草稿未能再次提交');
    confirmed=true;
    await readChat();
    await until(()=>byId('pending').hidden,'新日志没有确认消息');
    if(sessionStorage.getItem('cc:pending:fixture:'+existing))throw Error('确认后的待投递记录未清除');
    menu=true;screenRevision++;refreshScreen();
    await until(()=>!byId('native-panel').inert&&byId('translation').textContent.includes('模型选择'),'原生菜单没有中文说明');
    if(byId('native-panel').getBoundingClientRect().bottom>byId('message-form').getBoundingClientRect().top)throw Error('原生菜单覆盖输入框');
    editor.value='菜单结束后再发';editor.dispatchEvent(new Event('input'));
    await sendChat();
    if(submissions.length!==2||!editor.value)throw Error('菜单未结束时提交了消息');
    menu=false;screenRevision++;refreshScreen();
    await until(()=>byId('native-panel').inert,'菜单结束后没有回到聊天');
    byId('show-terminal').click();
    await sendChat();
    if(submissions.length!==3||submissions[2].text!=='菜单结束后再发'||!byId('native-panel').inert)
        throw Error('仅展开原生面板时，空闲提示符仍阻止聊天发送');
    byId('show-terminal').click();
    let release;
    holdWrite=new Promise(resolve=>{release=resolve});
    term.input('a');
    for(const c of '中文bc')term.input(c);
    for(let i=0;i<3;i++)term.input('\x7f');
    term.input('\x1b[D');term.input('\x1b[D');term.input('\x1b[A');term.input('\r');term.input('\r');
    if(writes.length!==1)throw Error('同一终端并发发送了按键');
    if(writes[0].preview!==screenRevision)throw Error('按键未请求同步回传画面');
    if(paintFrame(opened,{revision:screenRevision-1,screen:'stale'}))throw Error('较慢的旧画面覆盖了按键预览');
    const previousReads=reads;
    await until(()=>reads>previousReads,'等待写回执时没有读取远端画面');
    holdWrite=null;release();
    const expected=['a','中文bc'+'\x7f'.repeat(3)+'\x1b[D'.repeat(2)+'\x1b[A','\r','\r'];
    await until(()=>writes.length===expected.length,'按键尚未送达');
    if(JSON.stringify(writes.map(w=>w.data))!==JSON.stringify(expected))throw Error('文字、退格、方向键或回车乱序');
    const pasted='\x1b[200~'+'字🌿'.repeat(2300)+'\x1b[201~';
    await write(pasted);
    const chunks=writes.slice(expected.length).map(w=>w.data);
    if(chunks.join('')!==pasted || chunks.some(c=>new TextEncoder().encode(c).length>8192
        || /[\uD800-\uDBFF]$|^[\uDC00-\uDFFF]/.test(c)))throw Error('粘贴被拆坏');
    holdWrite=new Promise(resolve=>{release=resolve});
    failWrite=true;const count=writes.length;term.input('x');term.input('\r');
    holdWrite=null;release();
    await until(()=>byId('error').textContent.includes('输入交付未确认'),'断线未提示');
    if(writes.length!==count+1)throw Error('交付未知后仍发送回车');
    failWrite=false;
    // The optional SSH stream must pipeline actual keys without local echo or replay.
    const NativeSocket=window.WebSocket, packets=[];
    try{
        window.WebSocket=class {
            static OPEN=1;
            readyState=1;
            send(data){packets.push(JSON.parse(data))}
            close(){this.readyState=3;this.onclose?.()}
        };
        document.body.dataset.ccStream='1';
        openKeyStream(inputQueue.target);
        const sock=keyStream.socket;
        const receive=value=>sock.onmessage({data:JSON.stringify(value)});
        receive({ready:true});
        const before=revision;
        await inputQueue?.sending;
        term.input('文');term.input('\x7f');term.input('\x1b[D');
        if(packets.length!==3||packets.some((p,i)=>p.seq!==i+1)||packets.map(p=>p.data).join('')!=='文\x7f\x1b[D'
            ||revision!==before)throw Error('连续按键等待了网络回执、乱序或提前回显 '+JSON.stringify([packets,before,revision]));
        receive({ack:1});receive({ack:2});
        if(!keyStream.sending)throw Error('过早确认输入');
        receive({ack:3});
        if(keyStream.sending)throw Error('输入仍在等待');
        write('q');await until(()=>packets.length===4,'断线前未送出文字');sock.close();write('\r');
        if(!keyStream.uncertain||packets.length!==4||writes.length!==count+1)throw Error('断线后重放了输入');
    }finally{
        closeKeyStream();delete document.body.dataset.ccStream;window.WebSocket=NativeSocket;
    }
    const oldSession=opened.session, beforeSwitch=writes.length;
    holdWrite=new Promise(resolve=>{release=resolve});
    const prior=write('r');term.input('\r');
    byId('new-session').click();
    await until(()=>opened.session!==oldSession && !byId('attach').disabled,'切换终端未完成');
    holdWrite=null;release();await prior;
    await write('p');
    const switched=writes.slice(beforeSwitch);
    if(switched.length!==2 || switched[0].session!==oldSession || switched[0].data!=='r'
        || switched[1].session!==opened.session || switched[1].data!=='p')throw Error('切换会话后仍交付旧按键');
    moved=true;
    byId('running-sessions').querySelector('button').click();
    await until(()=>byId('projects').value==='new-path'&&!byId('attach').disabled,'跨目录接回未加载新项目');
    if(opened.terminal!=='fixture-pty'||!byId('project-path').textContent.includes('项目乙')||
        new URL(location.href).searchParams.get('project')!=='new-path')throw Error('接回后仍绑定旧目录');
    byId('commands-open').click();
    byId('command-search').value='权限';
    byId('command-search').dispatchEvent(new Event('input'));
    if(!byId('command-list').children.length)throw Error('缺少原有中文命令说明');
    if(!byId('attach').title.includes('当前电脑') || !byId('mention').title.includes('执行设备'))throw Error('附件来源不明确');
    if(!document.querySelector('.work-grid .evidence') || !document.querySelector('link[href$="desktop-ui.css"]'))throw Error('未复用旧版的会话详情和样式');
    const ids=[...document.querySelectorAll('[id]')].map(e=>e.id);
    if(ids.length!==new Set(ids).size)throw Error('重复控件');
}

async function exerciseManagement() {
    const $id = id => document.getElementById(id);
    const check = (condition, message) => { if (!condition) throw Error(message); };
    const until = async (condition, message) => {
        for (let i=0;i<400;i++){if(condition())return;await new Promise(r=>setTimeout(r,10));}
        throw Error(message);
    };
    const click = (root,name) => {
        const b=[...root.querySelectorAll('button')].find(b=>b.textContent.trim()===name);
        check(b&&!b.disabled,'Missing enabled '+name);b.click();
    };
    const endpoint='a'.repeat(64), shared='b'.repeat(64);
    const caps=['node.management.v1','terminal.ssh'];
    const local={name:'Local',version:'0.8.10',platform:'linux',capabilities:caps};
    const remote={name:'Remote',version:'0.8.10',platform:'linux',capabilities:caps,control_version:1};
    const panel={local,csrf:'fixture',mesh:{domain:'mesh',members:[{endpoint,incarnation:'v1',name:'Remote',applied:true}],migration_pending:[]},directory:[{id:endpoint,...remote},{id:shared,name:'Shared',platform:'linux',capabilities:caps}],
        storage_devices:[{id:'peer/'+endpoint,kind:'peer',connection:'pair-1'}],
        peers:[{endpoint,ssh_user:'alice',result:{node:remote,route:'direct'},last_checked:new Date().toISOString()}]};
    const calls=[];
    let failNetwork=false, releaseLookups=0, serverConnection='pair-1', cliReads=0;
    let holdProcess=false, releaseProcess, processSample=1, processCpu=3, processWarning='采样暂时失败，保留上次结果';
    async function decide(accept) {
        const confirm = $id('confirm-dialog');
        await until(() => confirm.open, '缺少危险操作确认');
        check($id('confirm-description').textContent.includes('Remote') || $id('confirm-description').textContent.includes('Renamed'), '确认框未显示目标');
        confirm.querySelector(accept ? '#confirm-accept' : '[value="cancel"]').click();
        await until(() => !confirm.open, '确认框未关闭');
    }
    const usage={upload:{today:1024,bytes:4096,day_remaining:null,remaining:null,speed:0},
                 download:{today:2048,bytes:8192,day_remaining:null,remaining:null,speed:0}};
    let policy={zone:'UTC+08:00',reset:'00:00',upload_limit:null,download_limit:null,upload_day_limit:null,download_day_limit:null,upload_rate:null,download_rate:null};
    window.fetch=async(url,options={})=>{
        let value=panel;
        if(options.body){
            const p=JSON.parse(options.body);
            check(options.headers['X-Workbench-Node']==='fixture','Lost CSRF');
            if(p.action==='storage-cloud-summary')value={remotes:[]};
            else if(p.action==='update-catalog'){
                releaseLookups++;
                value={latest:'0.8.11',targets:['linux-x86_64']};
            }
            else if(p.action==='check') {
                check(p.endpoint===endpoint,'Rechecked an unrelated device');
                value={accepted:true};
            }
            else if(p.action==='refresh')value={accepted:true};
            else if(p.action==='node-manage'){
                calls.push(p);
                check([endpoint,'local'].includes(p.endpoint),'Unpaired target used');
                if(p.endpoint!== 'local' && p.connection!==serverConnection)
                    return new Response(JSON.stringify({error:'设备配对已变化'}),{status:409});
                const target=p.endpoint===endpoint?remote:local;
                value={accepted:true};
                if(p.operation==='status'){
                    value={...target,arch:'linux-x86_64',custom_name:target.name,owner:'alice',running:true,update:{phase:'available',latest:'0.8.11'}};
                }
                if(p.operation==='rename')target.name=p.params.name;
                if(p.operation==='cloud-summary')value={remotes:['drive','archive'].map(name=>({name,policy,usage,history:[]}))};
                if(p.operation==='cloud-capacity' && p.params.remote==='archive')
                    return new Response(JSON.stringify({error:'无法读取容量'}),{status:503});
                if(p.operation==='cloud-capacity')value={quota:{total:4096,used:1024,free:3072}};
                if(p.operation==='cloud-policy')policy=p.params.policy;
                if(p.operation==='agent-cli'&&p.params.mode==='update')value.job='fixture-cli';
                if(p.operation==='agent-info'){
                    const installed=calls.some(x=>x.operation==='agent-cli'&&x.params.mode==='install-sdk');
                    const updates=calls.filter(x=>x.operation==='agent-cli'&&x.params.mode==='update').length;
                    if(updates===1 && ++cliReads===2)return new Response(JSON.stringify({error:'短暂断联'}),{status:503});
                    const job=updates===2?{id:'fixture-cli',action:'update',phase:'error',message:'下载失败'}:
                        updates?{id:'fixture-cli',action:'update',phase:cliReads===1?'running':'complete',created:Date.now()/1000-9}:undefined;
                    value={agents:[{id:'claude-code',installed:true,ready:installed,job,version:cliReads>=3?'2.0.2':'2.0.1',sdk:{ready:installed,installable:!installed},
                        diagnostic:calls.some(x=>x.operation==='agent-refresh')?
                            {label:'控制台连接验证失败',message:'控制台实例已更换'}:
                            {label:'控制台启动失败',message:'无法监听本机端口（系统错误 10013）'}},
                        {id:'codex',installed:true,version:'codex 1.0',ready:true,skill:true,job:{phase:'idle'}}]};
                }
                if(['process-list','process-refresh'].includes(p.operation)){
                    value={sampled_at:processSample,refreshing:true,warning:processWarning,total:1,protected_pid:99,cpu_note:'test',processes:[{pid:42,name:'worker',cpu:processCpu,memory:1024,identity:'fixture-process'}]};
                    if(holdProcess)await new Promise(resolve=>{releaseProcess=resolve;});
                }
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
    await until(()=>$id('workspace-tabs').textContent.includes('设备')&&!$id('mesh-settings').disabled,'No node panel');
    click($id('workspace-tabs'),'设备');
    const choose=name=>[...$id('devices').querySelectorAll('.device-button')].find(b=>b.querySelector('.device-label').textContent===name).click();
    check(!$id('devices').textContent.includes('Shared'), 'Discovery-only row offered as member');
    choose('Remote');check(!$id('manage-device').disabled,'Paired remote lacks management');
    $id('manage-device').click();
    const dialog=$id('management-dialog'),body=$id('management-body'),tabs=$id('management-tabs');
    await until(()=>!body.inert&&body.querySelector('[aria-label="共享名称"]'),'No remote status');
    check(tabs.querySelectorAll('.management-group').length === 3 && tabs.querySelectorAll('button').length === 9, '节点管理未按三组展示九页');
    remote.copying=true;
    click(dialog,'刷新当前页');
    await until(()=>!body.inert&&body.textContent.includes('文件复制尚未结束'),'Copy interlock not shown');
    const buttonNamed=name=>[...body.querySelectorAll('button')].find(b=>b.textContent===name);
    check(buttonNamed('重启 Weviar').disabled && buttonNamed('安装 0.8.11').disabled &&
        !buttonNamed('检查更新').disabled,'Copy must block install and restart while still allowing a version check');
    remote.copying=false;
    click(dialog,'刷新当前页');
    await until(()=>!body.inert&&!buttonNamed('重启 Weviar').disabled,'Restart did not unlock');
    body.querySelector('[aria-label="共享名称"]').value='Renamed';
    click(body,'保存名称');
    await until(()=>remote.name==='Renamed'&&body.textContent.includes('Renamed')&&!body.inert,'Remote rename not displayed');
    check(local.name==='Local','Renamed the controller instead of the remote');
    const tab=async(name,text)=>{await until(()=>!body.inert,'Prior operation did not finish');click(tabs,name);await until(()=>!body.inert&&body.textContent.includes(text),'Missing '+name);};
    await tab('云盘配置','3 KiB');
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
    await tab('Agent 状态','codex 1.0');
    check(body.textContent.includes('控制台启动失败') && body.textContent.includes('系统错误 10013'),'未显示执行节点的具体失败原因');
    click(body,'重新检测能力');
    await until(()=>body.textContent.includes('控制台实例已更换'),'重新检测后没有更新诊断');
    click(body,'下载并安装');
    await decide(false);
    check(!calls.some(p=>p.operation==='agent-cli'),'取消 SDK 下载后仍发出了请求');
    click(body,'下载并安装');
    await decide(true);
    await until(()=>!body.inert && body.textContent.includes('已验证，可读取原生会话历史'),'SDK 状态未复检');
    check(!body.textContent.includes('控制台实例已更换'),'恢复后仍显示过期的检测错误');
    const sdkJobs=calls.filter(p=>p.operation==='agent-cli');
    check(sdkJobs.length===1 && sdkJobs[0].params.agent==='claude-code' && sdkJobs[0].endpoint===endpoint,
        'SDK 安装未绑定原设备或重复执行');
    click(body,'更新 CLI');
    await decide(true);
    await until(()=>body.textContent.includes('已用 9 秒'),'CLI 更新未显示耗时');
    check(buttonNamed('执行中…')?.disabled,'更新期间仍能重复提交');
    const notice=()=>$id('management-message').textContent;
    await until(()=>notice().includes('自动重查'),'丢失更新进度后未提示重查');
    await until(()=>notice().includes('CLI 更新已完成')&&notice().includes('2.0.2'),'未自动显示更新结果与新版本');
    check(cliReads===3&&calls.filter(p=>p.operation==='agent-cli').length===2,'重查时重复提交更新');
    click(body,'更新 CLI');
    await decide(true);
    await until(()=>notice().includes('下载失败')&&!buttonNamed('更新 CLI').disabled,'更新失败后没有显示原因并恢复操作');
    await tab('进程监控','worker');
    check($id('management-message').textContent===processWarning,'读取完成时清除了采样失败提示');
    processWarning='';
    // A sampling response already in flight must not invalidate an open confirmation.
    holdProcess=true;processSample++;
    await until(()=>releaseProcess,'No automatic process sampling');
    const stopBeforeConfirmation=buttonNamed('结束');
    click(body,'结束');
    await until(()=>$id('confirm-dialog').open,'缺少进程确认');
    holdProcess=false;releaseProcess();releaseProcess=null;
    await new Promise(resolve=>setTimeout(resolve,20));
    check(stopBeforeConfirmation.isConnected,'自动采样替换了正在确认的进程操作');
    await decide(false);
    check(!calls.some(p=>p.operation==='process-terminate'),'取消确认后仍执行了操作');
    // Polling preserves a draft filter and continues to update process measurements.
    const search=body.querySelector('[aria-label="PID / 进程名称"]');
    search.value='unfinished filter';search.focus();processSample++;processCpu=7;
    await until(()=>body.textContent.includes('7.0%'),'编辑筛选时进程采样没有继续刷新');
    check(!$id('management-message').textContent.includes('采样暂时失败'),'采样恢复后保留了过期错误');
    check(search.isConnected&&search.value==='unfinished filter'&&document.activeElement===search,'自动采样丢失了进程筛选输入或焦点');
    search.blur();
    // Manual refresh is a single in-flight operation, including while background sampling exists.
    holdProcess=true;
    await until(()=>releaseProcess,'No background process refresh');
    const releaseOld=releaseProcess;
    processSample++;processCpu=9;
    click(dialog,'刷新当前页');
    await until(()=>releaseProcess!==releaseOld,'Manual process refresh not issued');
    check($id('management-refresh').disabled&&body.inert,'手动采样未锁定重复刷新');
    const refreshes=calls.filter(p=>p.operation==='process-refresh').length;
    $id('management-refresh').click();
    check(calls.filter(p=>p.operation==='process-refresh').length===refreshes,'重复点击并发采样');
    holdProcess=false;releaseProcess();releaseProcess=null;
    await until(()=>!body.inert&&body.textContent.includes('9.0%'),'Manual process refresh did not settle');
    releaseOld();
    await new Promise(resolve=>setTimeout(resolve,20));
    check(body.textContent.includes('9.0%'),'较旧的自动采样覆盖了手动刷新结果');
    click(body,'结束');await decide(true);
    await until(()=>!body.inert&&calls.some(p=>p.operation==='process-terminate'),'Process operation missing');
    await tab('电源控制','重启设备');click(body,'重启设备');await decide(true);
    await until(()=>!body.inert&&calls.some(p=>p.operation==='power-action'),'Power operation missing');
    failNetwork=true;click(tabs,'网络与路由');
    await until(()=>!body.inert&&$id('management-message').textContent.includes('无法读取网络'),'Network error not shown');
    check(!body.textContent.includes('重启设备'),'Power controls remained active on the failed network tab');
    failNetwork=false;click(dialog,'刷新当前页');
    await until(()=>!body.inert&&body.textContent.includes('eth0'),'Network retry failed');
    await tab('节点配置','切换接入端口');
    check(!body.textContent.includes('保存配对') && !body.textContent.includes('取消配对'), 'obsolete pairing controls are exposed');
    await tab('运行环境','git 2.56');
    await tab('运行日志','remote log');
    check(calls.every(p=>p.endpoint===endpoint),'Management escaped its selected node');
    const stop=calls.find(p=>p.operation==='process-terminate');
    check(stop.params.pid===42&&stop.params.identity==='fixture-process','Lost process identity');
    // The peer can reject the old generation before a panel refresh reports it.
    serverConnection='pair-2';
    const priorCalls=calls.length;
    click(dialog,'刷新当前页');
    await until(()=>!body.inert&&$id('management-message').textContent.includes('设备配对已变化'),'Stale management request was not rejected');
    check(calls.length===priorCalls+1&&calls.at(-1).connection==='pair-1','Dialog lost original pairing identity');
    // A new snapshot must close the old dialog before it can issue more requests.
    panel.storage_devices[0].connection=serverConnection;
    await load();
    await load();
    await until(()=>!dialog.open&&$id('operation-message').textContent.includes('目标设备连接已变化'),'Changed pairing left its old management dialog open');
    check(calls.length===priorCalls+1,'Pairing refresh sent another management request');
    click($id('workspace-tabs'),'设备');$id('device-overview').click();$id('manage-batch').click();
    check(body.querySelectorAll('input[type=checkbox]').length===2,'Batch must contain local and paired target only');
    await until(()=>!body.inert,'Batch did not read current node status');
    click(body,'全选');click(body,'检查更新');
    // The browser can deliver the previous close event while these reads are pending.
    dialog.dispatchEvent(new Event('close'));
    await until(()=>!body.inert&&buttonNamed('安装所选节点的更新')?.disabled===false,'Batch release did not match the nodes');
    check(releaseLookups===1&&!calls.some(p=>p.operation==='update-check'),'Each node performed its own release lookup');
    check(calls.some(p=>p.endpoint===endpoint&&p.operation==='status'&&p.connection==='pair-2'),
        'New batch dialog did not capture the current pairing');
}

function browserCheck(t, file, exercise, claude = false, narrow = false) {
    const bins = process.env.CHROME_BIN ? [process.env.CHROME_BIN] : ['google-chrome','chromium','chromium-browser'];
    const chrome = bins.find(bin => process.platform === 'win32' && path.isAbsolute(bin)
        ? fs.existsSync(bin) : spawnSync(bin,['--version'],{encoding:'utf8'}).status === 0);
    assert.ok(chrome, 'Chrome or Chromium required');
    const dir = fs.mkdtempSync(path.join(os.tmpdir(),'wevia-console-ui-'));
    t.after(()=>fs.rmSync(dir,{recursive:true,force:true}));
    const root = path.resolve(__dirname,'..');
    let html = fs.readFileSync(path.join(root,file),'utf8').replace(/(href|src)="\/(?:(?:assets|vendor)\/)?([^"/]+)"/g,
        (_,attr,name)=>attr+'="'+pathToFileURL(path.join(root,['markdown-it.min.js','xterm.js','xterm.css'].includes(name)?'vendor/'+name:name)).href+'"');
    if (claude) html = html.replace(/<!-- standalone -->[\s\S]*?<!-- \/standalone -->/g,'').replace('<body>','<body class="wevia-node-claude" data-native-history="available" data-native-rename="available" data-native-fork="available" data-execution-device="执行设备测试">');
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
    const {stdout,stderr,status,error} = spawnSync(chrome,['--headless','--no-sandbox','--disable-gpu','--disable-dev-shm-usage','--force-prefers-reduced-motion',
        '--window-size=1440,960','--user-data-dir='+path.join(dir,'profile'),'--virtual-time-budget=14000','--dump-dom',pathToFileURL(page).href],
        {encoding:'utf8',timeout:35000});
    assert.ifError(error);assert.equal(status,0,stderr);
    assert.match(stdout.slice(stdout.lastIndexOf('<body')), /CONSOLE_PASS<\/body>/);
}
test('unified node workspace keeps existing operations and selected terminal identity', t=>browserCheck(t,'nodes.html',exerciseNode));

async function exerciseCodex() {
    const get = name => document.getElementById('agents-'+name);
    const check = (ok,msg)=>{ if(!ok) throw Error(msg); };
    const until = async fn=>{
        for(let i=0;i<100;i++) { if(fn()) return; await new Promise(r=>setTimeout(r,20)); }
        throw Error('等待 Codex 界面超时 '+get('status')?.textContent+' '+get('notice')?.textContent);
    };
    const caps=['agent.codex.owned.v1','agent.codex.delegate','agent.codex.history.v1','terminal.background.v1','agent.codex.limits.v1','project.agent.mcp.v1'];
    const endpoint='b'.repeat(64);
    const panel={local:{name:'fixture',platform:'linux',ssh_account:'test',capabilities:caps},csrf:'fixture',directory:[],
        peers:[{endpoint,connection:'remote',ssh_user:'other',name:'old',result:{node:{platform:'linux',capabilities:[]}}}]};
    const thread={thread_id:'01234567-89ab-cdef-0123-456789abcdef',workspace:'/fixture',title:'<b>原生会话</b>'};
    const local='a'.repeat(64), member={endpoint:local,member:'self',incarnation:'current',local:true,name:'Desk'};
    const device={...member,device_id:local,device_name:'Desk',available:true};
    panel.mesh={domain:'mesh',members:[member,{endpoint,member:'other',incarnation:'remote'}]};
    panel.directory_self=local;
    panel.storage_devices=[{id:'local',kind:'local',path:'/folder',platform:'linux'}];
    const calls=[];
    let connected=false, record, releaseModels, releaseHistory;
    window.EventSource=class {addEventListener(){} close(){}};
    window.fetch=async(_,options={})=>{
        const p=options.body && JSON.parse(options.body);
        let data=panel;
        if(p?.action==='agent-codex') {
            const a=p.arguments;
            calls.push(p);
            if(p.id==='agent.codex.limits') data={windows:[{name:'codex',minutes:10080,used_percent:24,resets_at:1798327175}]};
            if(p.id==='agent.codex.sessions') data={owner_account:'test',sessions:[thread,{...thread,thread_id:'other',title:'项目专属',project_bound:true}]};
            if(p.id==='agent.codex.models') {
                await new Promise(resolve=>{releaseModels=resolve;});
                data={models:[{slug:'fixture-model',supported_reasoning_levels:[{effort:'low'}]}]};
            }
            if(p.id==='agent.codex.history' && record && !releaseHistory)
                await new Promise(resolve=>{releaseHistory=resolve;});
            if(p.id==='agent.codex.history') data={owner_account:'test',thread,next_cursor:a.cursor?null:'older',
                turns:[{messages:[{role:'user',text:a.cursor?'早期内容':'提问'},{role:'assistant',text:'<script>原样显示 **回复** ![图](https://example.invalid/pixel)'}]}]};
            if(p.id==='agent.codex.submit') {
                if(!connected) throw Error('模拟断线');
                record={id:'codex_'+a.request_id,phase:'complete',codex_session_id:thread.thread_id,
                    project_binding:{id:a.weviar_project.project_id,main_directory:a.weviar_project.directory_id},
                    result:{content:[{type:'text',text:'metadata'},{type:'text',text:'回执正文'}]}};
                data={task:{id:record.id,owner_account:'test'},record};
            }
        } else if(p?.action==='project-list') {
            data={devices:[device],local_device_id:local,projects:[{id:'demo',name:'测试工程',
                directories:[{...device,id:'main',active:true,path:'/fixture'}]}]};
        } else if(p?.action==='storage-browse') {
            data={path:'/folder',native_path:'/folder',parent:'/',entries:[],breadcrumbs:[],total:0,matched:0};
        } else if(p?.action==='node-manage') {
            if(p.operation==='agent-info') data={agents:[],codex_owner_tasks:true};
            if(p.operation==='project-agent-sessions') data={sessions:record?[{native_session_id:thread.thread_id,path:'/fixture',main_directory:'main',label:'项目专属'}]:[]};
            if(p.operation==='codex-task-list') data={jobs:[record],total:1};
            if(p.operation==='codex-task-get' && p.params.id===record.id) data=record;
        }
        return new Response(JSON.stringify(data),{status:200});
    };
    await until(()=>document.querySelector('[data-key=agents] button'));
    const open=()=>document.querySelector('[data-key=agents] button').click();
    open();
    await until(()=>get('list').firstChild);
    get('search').value='关键字';
    get('find').requestSubmit();
    await until(()=>get('list').firstChild);
    check(calls.at(-1).arguments.query==='关键字' && !get('list').querySelector('b'),'检索没有使用原生查询或错误插入 HTML');
    get('list').firstChild.click();
    await until(()=>!get('older').hidden);
    check(get('items').textContent.includes('<script>') && get('dir').readOnly,'查看历史时丢失正文或目录未绑定');
    check(get('items').querySelector('.agent-answer strong') && !get('items').querySelector('script,img'),'回复不得加载远端图片或直接解释 HTML');
    get('older').click();
    await until(()=>get('items').textContent.startsWith('你早期内容'));
    check(!calls.some(c=>c.id.endsWith('submit')),'浏览历史不应发起轮次');
    check(document.documentElement.scrollWidth<=innerWidth+1,'Agent 页面溢出');
    get('prompt').value='合成续接请求';
    const sendDisconnected=async()=>{
        const before=calls.length;
        get('compose').requestSubmit();
        await until(()=>calls.length>before && !get('send').disabled && !get('receipt').hidden);
        return calls.at(-1).arguments;
    };
    const first=await sendDisconnected();
    check(first.write===true && first.approvals_reviewer==='auto_review' && first.owner_account==='test' && first.session.action==='resume' &&
        first.session.thread_id===thread.thread_id && first.workspace===thread.workspace,'续接目标或默认权限错误');
    check((await sendDisconnected()).request_id===first.request_id,'未知结果重复派单');
    get('write').value='user';
    const manual=await sendDisconnected();
    check(manual.write && manual.approvals_reviewer==='user' && manual.request_id!==first.request_id,'审批方式未绑定原收据');
    get('write').value='read_only';
    get('write').dispatchEvent(new Event('change'));
    get('mode').value='fork';
    const fork=await sendDisconnected();
    check(fork.session.action==='fork' && fork.request_id!==first.request_id,'分叉误用了续接收据');
    get('models').click();
    await until(()=>releaseModels);
    connected=true;
    get('new').click();
    releaseModels();
    await new Promise(resolve=>setTimeout(resolve,20));
    check(get('model').options.length===1 && get('receipt').hidden,'新会话残留了旧模型或任务');
    get('quota').click();
    await until(()=>get('options').textContent.includes('剩余 76%'));
    check(get('options').textContent.includes('7 天') && calls.at(-1).id==='agent.codex.limits','限额没有使用原生窗口');
    get('dialog').close();
    get('browse').click();
    const confirm=document.getElementById('picker-confirm');
    await until(()=>document.getElementById('project-picker').open && !confirm.disabled);
    confirm.click();
    check(get('dir').value==='/folder' && !get('dir').readOnly,'选择文件夹错误');
    get('project').value='/fixture';
    get('project').dispatchEvent(new Event('change'));
    await until(()=>get('list').querySelector('button'));
    check(!get('list').textContent.includes('项目专属'),'节点目录混入了绑定项目的对话');
    get('prompt').value='本地草稿';
    get('choose').click();
    await until(()=>get('options').querySelector('button'));
    get('options').querySelector('button').click();
    check(get('dir').value==='/fixture' && get('dir').readOnly && get('skip-option').hidden,'项目身份未绑定');
    check(!get('prompt').value && get('choose').getAttribute('aria-pressed')==='true','同路径项目继承了节点草稿');
    get('prompt').value='项目草稿';
    get('local').click();
    check(get('prompt').value==='本地草稿' && !get('dir').readOnly,'节点草稿或可编辑路径丢失');
    get('choose').click();
    await until(()=>get('options').querySelector('button'));
    get('options').querySelector('button').click();
    check(get('prompt').value==='项目草稿','未恢复独立的项目草稿');
    releaseModels=null;
    get('models').click();
    await until(()=>get('model').options.length===2);
    check(!releaseModels,'相同目录应复用已返回的模型列表');
    get('model').value='fixture-model';
    get('model').dispatchEvent(new Event('change'));
    get('effort').value='low';
    get('prompt').value='合成新会话';
    const previousReads=calls.filter(c=>c.id==='agent.codex.history').length;
    get('compose').requestSubmit();
    const dialog=document.getElementById('management-dialog');
    await until(()=>releaseHistory);
    check(get('items').textContent.includes('回执正文') && !get('items').textContent.includes('metadata') &&
        get('send').disabled,'历史返回前应显示答复，不能把机器回执暴露为对话或提前允许续接');
    releaseHistory();
    await until(()=>record && get('items').textContent.includes('提问') && !get('send').disabled);
    const sent=calls.filter(c=>c.id==='agent.codex.submit').at(-1).arguments;
    check(!sent.workspace && sent.weviar_project?.directory_id==='main' && sent.weviar_project.incarnation==='current' &&
        sent.weviar_project.project_id==='demo' && sent.skip_git_repo_check && !sent.write && !sent.approvals_reviewer,'项目请求丢失绑定或改变写权限');
    check(sent.model==='fixture-model' && sent.reasoning_effort==='low' && get('effort').value==='low' &&
        !get('items').textContent.includes('回执正文'),'续接丢失用户选择的模型强度或回执与原生历史重复');
    check(!dialog.open && calls.filter(c=>c.id==='agent.codex.history').length>previousReads,'完成后应在当前对话读取本轮新结果');
    check(get('dir').readOnly && get('dir').value===thread.workspace,'完成任务没有回到原生会话目录');
    const count=calls.length;
    get('list').firstChild.click();
    await until(()=>get('items').textContent.includes('提问'));
    check(calls.length===count,'重复打开同一线程重新查询了远端历史');
    get('reload').click();
    await until(()=>calls.length>count);
    get('tasks').click();
    await until(()=>get('list').textContent.includes('已完成'));
    check(!dialog.open,'查派单不应打开节点管理');
    get('prompt').value='线程草稿';
    selectDevice(endpoint);
    open();
    check(!get('empty').hidden && get('work').hidden && !get('items').textContent,'老节点显示了其他账户的历史');
    get('device').value='local';
    get('device').dispatchEvent(new Event('change'));
    await until(()=>get('items').textContent.includes('提问'));
    check(get('prompt').value==='线程草稿','切换设备丢失了当前对话或草稿');
}
async function exerciseAgents() {
    const get=name=>document.getElementById('agents-'+name);
    const check=(ok,msg)=>{if(!ok) throw Error(msg);};
    const until=async fn=>{
        for(let i=0;i<100;i++){if(fn())return;await new Promise(r=>setTimeout(r,15));}
        throw Error('等待 Agent 界面超时 '+get('status').textContent+' '+get('notice').textContent);
    };
    const cc=['agent.claude-code','agent.claude-code.console','agent.claude-code.history','agent.codex.owned.v1','agent.claude.panel.v1','agent.panel.v1','project.agent.mcp.v1'];
    const id='b'.repeat(64),calls=[];
    const panel={local:{name:'Desk',platform:'linux',ssh_account:'me',capabilities:[...cc,'agent.codex.history.v1']},
        csrf:'fixture',directory:[],peers:[{endpoint:id,name:'Remote',ssh_user:'user',connection:'v1',
            result:{node:{name:'Remote',platform:'linux',capabilities:cc}}}]};
    const provider=label=>[...get('providers').children].find(b=>b.textContent===label);
    const remoteDevice={endpoint:id,device_id:id,member:'peer',incarnation:'epoch',device_name:'Remote',available:true};
    panel.directory_self='a'.repeat(64);
    panel.mesh={domain:'test',members:[{endpoint:panel.directory_self,local:true,member:'self',incarnation:'local'},remoteDevice]};
    panel.storage_devices=[{id:'peer/'+id,kind:'peer',platform:'linux',connection:'v1',path:'/'}];
    const desk={...panel.mesh.members[0],device_id:panel.directory_self,device_name:'Desk',available:true};
    panel.storage_devices.push({id:'local',kind:'local',platform:'linux',path:'/'});
    let release,releaseIndex,offline=false;
    window.EventSource=class {addEventListener(){} close(){}};
    window.fetch=async(_,options={})=>{
        const p=options.body && JSON.parse(options.body);
        if(!p)return Response.json(panel);
        const a=p.arguments;
        calls.push(p);
        if(p.id==='agent.codex.sessions')return Response.json({owner_account:'me',sessions:[]});
        if(p.action==='project-list')return Response.json({devices:[remoteDevice,desk],local_device_id:panel.directory_self,
            projects:[{id:'mesh-project',name:'远端工程',directories:[{...remoteDevice,id:'main',path:'/demo'},
                {...desk,id:'desk',path:'/desk'},{...desk,id:'lib',path:'/lib'}]}]});
        if(p.operation==='project-agent-sessions' && p.endpoint==='local'){
            if(offline)throw Error('模拟暂时离线');
            if(p.params.agent==='claude')return Response.json({sessions:[]});
            await new Promise(resolve=>releaseIndex=resolve);
            return Response.json({sessions:[{native_session_id:'desk-thread',main_directory:'lib',path:'/lib',
                updated_at:'2026-01-02',label:'本机工程对话'}]});
        }
        if(p.id==='agent.codex.history')return Response.json({owner_account:'me',thread:{thread_id:a.thread_id,workspace:'/lib'},
            turns:[{messages:[{role:'assistant',text:'本机工程正文'}]}]});
        if(p.operation==='project-agent-sessions')return Response.json({sessions:[
            {id:'existing',native_project_id:'p',main_directory:'main',path:'/demo',label:'织域项目历史'},
            {id:'stale',native_project_id:'p',main_directory:'main',path:'/old',label:'旧目录历史'}]});
        if(p.operation==='project-claude-open')return Response.json({id:'p',session:'bound'});
        if(p.operation==='agent-workspace')return Response.json({git:true,branch:'test-branch',diff:'+changed',files:['src/main.rs']});
        if(p.action!=='agent-claude')throw Error('意外请求 '+p.action);
        const remote=a.device===id;
        const reply=data=>Response.json({owner_account:remote?'user':'me',device:a.device,...data});
        switch(p.id){
            case 'agent.claude.projects':return reply({projects:[{id:'p',workspace:'/demo',name:'Demo'}]});
            case 'agent.claude.options':return reply({models:[{value:'sample',displayName:'Sample',supportedEffortLevels:['low','high']}]});
            case 'agent.claude.configure':return reply({ok:true});
            case 'agent.claude.live':
                if(a.session==='s')return reply({session_id:a.session,phase:'working',revision:1,
                    partial:a.after===40?'先查':'',tool_count:a.revision?42:0,
                    tools:a.revision?Array.from({length:30},(_,id)=>({id:String(id),name:'Read'})):[],
                    tail:{source:'src',after:a.revision?82:40,messages:a.after===40&&a.revision?
                        [{role:'user',text:'续接'},{role:'assistant',text:'先查真机状态'}]:[]}});
                return reply({session_id:a.session,phase:'working',partial:'合成增量',
                pending:[{id:'approval',name:'Edit',details:'{"file_path":"main.rs"}'}],
                tools:Array.from({length:30},(_,id)=>({name:'Read',id:String(id)})),context:{totalTokens:42}});
            case 'agent.claude.respond':return reply({ok:true});
            case 'agent.claude.interrupt':return reply({ok:true});
            case 'agent.claude.limits':return reply({usage:{five_hour:{utilization:35}}});
            case 'agent.claude.sessions':return reply({sessions:[{session_id:'s',title:'远端对话',last_modified:1000}]});
            case 'agent.claude.messages':
                if(!remote)await new Promise(r=>release=r);
                return reply({messages:[{role:'assistant',text:!remote?'迟到的本机回复':a.before?'第一段':'第二段'}],
                    before:a.before?0:14,source:'src',after:a.before?14:40});
            case 'agent.claude.create':return reply({session_id:'new'});
            case 'agent.claude.resume':return reply({session_id:a.session});
            case 'agent.claude.send':return reply({id:'queued',session_id:a.session});
            default:throw Error('意外能力 '+p.id);
        }
    };
    await until(()=>document.querySelector('[data-key=agents] button'));
    document.querySelector('[data-key=agents] button').click();
    await until(()=>get('providers').childElementCount || !get('empty').hidden);
    check(provider('Codex')&&provider('Claude Code'),'双 Agent 未提供选择');
    provider('Claude Code').click();
    await until(()=>get('list').firstChild);
    get('list').firstChild.click();
    await until(()=>release);
    provider('Codex').click();
    provider('Claude Code').click();
    await until(()=>get('list').firstChild);
    check(calls.filter(c=>c.id==='agent.claude.messages').length===1,'切换回来没有复用尚未完成的会话读取');
    get('device').value=id;
    get('device').dispatchEvent(new Event('change'));
    await until(()=>get('list').firstChild);
    check(!provider('Codex') && !get('work').hidden && get('empty').hidden,'仅 CC 的设备被 Codex 能力门槛拦截');
    get('list').firstChild.click();
    await until(()=>get('items').textContent.includes('第二段'));
    release();
    get('older').click();
    await until(()=>get('items').textContent.includes('第一段'));
    check(!get('items').textContent.includes('迟到') && calls.findLast(c=>c.id==='agent.claude.messages')?.arguments.source==='src','跨设备串页或分页缺少原日志标识');
    check(!calls.some(c=>/resume|send|create/.test(c.id)),'查看历史启动了模型');
    check(!calls.some(c=>c.arguments?.device===id && c.action!=='agent-claude'),'仅 CC 的设备请求了 Codex');
    check(get('write-option').hidden && get('mode').hidden && !get('model').hidden && !get('cc-mode').hidden,'Claude 的权限和模型控件未按能力切换');
    const send=async(text,session)=>{
        get('prompt').value=text;
        get('compose').requestSubmit();
        await until(()=>calls.some(c=>c.id==='agent.claude.send' && c.arguments.session===session)&&!get('send').disabled);
        const request=calls.find(c=>c.id==='agent.claude.send' && c.arguments.session===session).arguments;
        check(request.text===text && request.connection==='v1' && request.owner_account==='user' && request.id==='p','发送未绑定原账户');
    };
    await send('续接','s');
    await until(()=>get('partial').textContent.includes('先查'));
    await until(()=>get('items').textContent.includes('先查真机状态')&&!get('partial').textContent);
    check(get('steps').textContent.includes('工具活动 · 42') && get('steps').textContent.includes('最近 30 次调用'),'显示上限被当作总数');
    check(get('steps').textContent.includes('Read') && get('items').textContent.split('续接').length===2 &&
        get('items').textContent.includes('第一段'),'工具期间丢失正文、重复回显或覆盖了翻页历史');
    get('new').click();
    await send('新建','new');
    check(calls.filter(c=>c.id==='agent.claude.resume').length===1 && calls.filter(c=>c.id==='agent.claude.create').length===1,'错误重建会话');
    get('new').click();
    get('choose').click();
    await until(()=>get('options').querySelector('button'));
    get('options').querySelector('button').click();
    await until(()=>get('model').options.length===2);
    get('model').value='sample';
    get('model').dispatchEvent(new Event('change'));
    get('effort').value='low';
    await until(()=>releaseIndex && get('list').textContent.includes('织域项目历史'));
    check(!get('list').textContent.includes('本机工程对话'),'慢节点阻塞了远端列表');
    get('find').requestSubmit();
    releaseIndex();
    await until(()=>get('list').firstChild?.textContent.includes('本机工程对话'));
    check(get('list').firstChild.textContent.includes('Desk · Codex') && get('list').textContent.includes('Remote · Claude Code'),'会话缺少来源');
    get('list').firstChild.click();
    await until(()=>get('items').textContent.includes('本机工程正文'));
    check(get('device').value==='local' && get('dir').value==='/lib' && provider('Codex').getAttribute('aria-pressed')==='true','未切换到原设备、Agent 和目录');
    await until(()=>get('list').querySelector('[data-id="existing"]'));
    get('list').querySelector('[data-id="existing"]').click();
    await until(()=>get('items').textContent.includes('第二段') && get('device').value===id);
    check(calls.filter(c=>c.operation==='project-agent-sessions').length===3,'聚合重复查询同节点多目录或未复用请求');
    check(get('dir').value==='/demo' && provider('Claude Code').getAttribute('aria-pressed')==='true','未恢复远端 Claude 会话');
    await send('跨节点续接','existing');
    check(!calls.some(c=>c.operation==='project-claude-open') && calls.filter(c=>c.operation==='project-agent-sessions' && c.endpoint==='local').length===2,
        '续接错误新建会话或刷新了无关节点');
    get('new').click();
    await until(()=>get('model').options.length===2);
    get('model').value='sample';
    get('model').dispatchEvent(new Event('change'));
    get('effort').value='low';
    get('cc-mode').value='plan';
    check(!get('effort').hidden && get('project').hidden,'CC 未显示思考强度或仍展示另一个目录');
    await send('项目对话','bound');
    const settings=calls.find(c=>c.id==='agent.claude.configure')?.arguments;
    check(settings?.session==='bound' && settings.device===id && settings.effort==='low' &&
        settings.model==='sample' && settings.mode==='plan','设置未送达项目绑定的原会话');
    get('details').click();
    get('git').click();
    await until(()=>get('changes').textContent.includes('test-branch'));
    get('diff').click();
    await until(()=>get('changes').querySelector('.added'));
    get('close').click();
    get('quota').click();
    await until(()=>get('options').textContent.includes('65%'));
    get('dialog').close();
    await until(()=>get('partial').textContent.includes('合成增量'));
    check(get('steps').textContent.includes('至少 30'),'旧执行端的滚动窗口被标成精确总数');
    check(get('tokens').textContent.includes('42') && !get('stop').hidden,'丢失实时用量或停止操作');
    get('questions').querySelector('button').click();
    await until(()=>calls.some(c=>c.id==='agent.claude.respond'&&c.arguments.request_id==='approval'));
    get('stop').click();
    await until(()=>calls.some(c=>c.id==='agent.claude.interrupt'&&c.arguments.session==='bound'));
    const launch=calls.find(c=>c.operation==='project-claude-open');
    check(launch?.endpoint===id && launch.connection==='v1' && launch.params.project.member==='peer' &&
        launch.params.project.project_id==='mesh-project' && calls.some(c=>c.operation==='project-agent-sessions' && c.endpoint===id && c.params.project_id==='mesh-project') &&
        get('list').textContent.includes('织域项目历史') && !get('list').textContent.includes('旧目录历史'),
        '项目对话或历史列表未绑定远端项目和有效目录');
    offline=true;
    get('refresh').click();
    await until(()=>get('notice').textContent.includes('未读取') && get('list').textContent.includes('织域项目历史'));
    check(!get('list').textContent.includes('本机工程对话'),'刷新失败后仍显示旧节点可续接');
    check(document.documentElement.scrollWidth<=innerWidth+1,'Agent 工作区溢出');
}
test('通用 Agent 工作区切换设备和提供方，Claude 原生历史与收发',t=>browserCheck(t,'nodes.html',exerciseAgents));
test('Codex 原生检索、分页、续接与断线回执',t=>browserCheck(t,'nodes.html',exerciseCodex));
test('Codex 原生对话在窄屏可操作',t=>browserCheck(t,'nodes.html',exerciseCodex,false,true));
test('Claude terminal uses the execution device folder picker and Chinese controls', t=>browserCheck(t,'cc.html',exerciseClaude,true));
test('Claude terminal pins writes, receipts, settings and local draft imports to their original session',t=>browserCheck(t,'cc.html',exerciseClaudeOwnership,true));
test('Claude terminal notification recovery and controls fit a narrow viewport', t=>browserCheck(t,'cc.html',exerciseClaude,true,true));
test('Claude refresh preserves both the unconfirmed prompt and next draft without replay', t=>browserCheck(t,'cc.html',exerciseClaudeReload,true));
test('unified node tables and operations fit a 360px viewport with the rail open', t=>browserCheck(t,'nodes.html',exerciseNode,false,true));

test('remote management keeps the selected device and routes batch updates independently', t=>browserCheck(t,'nodes.html',exerciseManagement));

async function exerciseProjects() {
    const id = key => document.getElementById(key);
    const click = (parent,label) => {
        const control = [...parent.querySelectorAll('button')].find(b=>b.textContent.trim()===label);
        if (!control || control.disabled) throw Error('不能点击 '+label);
        control.click();
    };
    const check = (condition,message) => { if (!condition) throw Error(message); };
    const until = async (condition,message) => {
        for (let i=0;i<100;i++) { if (condition()) return; await new Promise(r=>setTimeout(r,10)); }
        throw Error(message);
    };
    const a = 'a'.repeat(64), b = 'b'.repeat(64);
    const members = [a,b].map((endpoint,i)=>({endpoint,member:'member'+i,incarnation:'generation'+i,local:!i,name:i?'Windows 节点':'工作站'}));
    const devices = members.map(m=>({...m,device_id:m.endpoint,device_name:m.name,available:true}));
    const sources = [{id:'local',kind:'local',platform:'linux',path:'/work'},
        {id:'peer/'+b,kind:'peer',platform:'windows',path:'/',connection:'connection-b'}];
    const panel = {directory_self:a,csrf:'fixture',mesh:{domain:'fixture-domain',members,projects_revision:0},directory:[],
        local:{name:'工作站',platform:'linux',capabilities:['terminal.sessions']},storage_devices:sources,
        peers:[{endpoint:b,connection:'connection-b',last_checked:'2000-01-01T00:00:00Z',
            result:{node:{name:'Windows 节点',capabilities:['terminal.sessions']},resources:{sampled_at:1}}}]};
    const calls = [], projects = [];
    let opened, answered=false, deferPath, delayedPath, lostCreation=true;
    let holdCatalog=false, releaseCatalog, holdLaunch=false, releaseLaunch;
    const heldReads = new Map();
    let holdSessions, releaseSessions;
    const task={id:'codex_fixture',project_binding:{id:'p'},phase:'waiting_input'};
    window.open = ()=>({closed:false,location:{replace(url){opened=url;}},close(){this.closed=true;}});
    window.fetch = async (_,options={})=>{
        const p=options.body && JSON.parse(options.body);
        let value=panel;
        if (p) {
            calls.push(p);
            if (p.action==='project-list') {
                if (holdCatalog) await new Promise(resolve=>{releaseCatalog=resolve;});
                value={projects,devices,local_device_id:a};
            }
            else if (p.action==='storage-browse') {
                let path=p.location.path;
                if (deferPath && path===deferPath) await new Promise(resolve=>{delayedPath=resolve;});
                if (path.startsWith('/queued/')) await new Promise(resolve=>heldReads.set(path,resolve));
                if (p.location.native_path && path==='W:\\') path='/W:/';
                const entries=path==='/'?[{name:'W:',path:'/W:/',directory:true}]:
                    path==='/W:/'?[{name:'子目录',path:'/W:/child',directory:true}]:[];
                const native=path==='/W:/'?'W:\\':path==='/'?null:path;
                const next=path==='/W:/' && !p.after ? [false,'first'] : null;
                value={path,parent:path,breadcrumbs:[],connection:p.location.connection,entries,next,
                    native_path:p.project_directory?native:undefined,total:entries.length,matched:entries.length};
            } else if (p.action==='storage-sources') value={sources,available:true};
            else if (p.action==='storage-status') value={jobs:[]};
            else if (p.action==='storage-cloud-summary') value={remotes:[]};
            else if (p.action==='storage-mkdir') value={location:{...p.location,path:p.location.path+'/'+p.name}};
            else if (p.action==='project-create' || p.action==='project-directory-add') {
                const owner=devices.find(d=>d.device_id===p.device_id);
                check(p.member===owner.member && p.incarnation===owner.incarnation,'目录未绑定选择的成员身份');
                const d={...owner,id:'d'+projects.length,active:true,path:p.path};
                check(p.local_incarnation===members[0].incarnation,'未核验操作面板的入域代次');
                check(/^[a-f0-9]{32}$/.test(p.request_id),'登记请求缺少重试身份');
                if (p.action==='project-create') {
                    if (!projects.length) projects.push({id:'p',name:p.name,directories:[d]});
                    if (lostCreation) {lostCreation=false;throw Error('模拟返回丢失');}
                    check(calls.find(c=>c.action==='project-create').request_id===p.request_id,'重复创建更换了请求编号');
                } else projects[0].directories.push(d);
                value={project_id:'p',directory_id:d.id};
            } else if (p.operation==='project-agent-sessions') {
                if (holdSessions===p.params.project_id) await new Promise(resolve=>{releaseSessions=resolve;});
                value={sessions:p.endpoint===b?[{id:'linked-session',label:'原生会话',path:'W:\\',main_directory:'d1'}]:[]};
            } else if (p.operation==='project-codex-submit' || p.operation==='project-claude-open') {
                if (holdLaunch) await new Promise(resolve=>{releaseLaunch=resolve;});
                if (p.operation==='project-codex-submit') {
                    task.id='codex_'+p.params.arguments.request_id;
                    value={record:task};
                } else value={route:'native-route',session:p.params.session};
            }
            else if (p.operation==='agent-info') value={agents:[],codex_owner_tasks:true};
            else if (p.operation==='codex-task-list') value={jobs:[task],total:1};
            else if (p.operation==='codex-task-get') value={...task,result:{content:[{text:'合成输出'}]},pending:answered?[]:[
                {id:'ticket',questions:[{id:'confirm',question:'选择范围',options:[{label:'本目录'}]}]}]};
            else if (p.operation==='codex-task-respond') {
                check(p.endpoint===b && p.connection==='connection-b' && p.params.id===task.id && p.params.request_id==='ticket'
                    && p.params.answers.confirm==='本目录','回答未绑定原始任务和设备');
                answered=true;task.phase='complete';value={accepted:true};
            }
            else if (p.action==='claude-open') value={url:'http://127.0.0.1:18412/'};
            else if (p.action==='terminal-new') value={session:{id:'1234567890abcdef'}};
            else if (p.action==='terminal-attach') value={launched:false,ssh_command:'fixture'};
            else value={};
        }
        return new Response(JSON.stringify(value));
    };
    await new Promise(r=>document.addEventListener('DOMContentLoaded',r,{once:true}));
    await until(()=>!id('mesh-settings').disabled,'未初始化节点');
    const tabs=id('workspace-tabs');
    click(tabs,'项目');
    await until(()=>!id('project-create').disabled,'项目未加载');
    const beforeRevision=calls.filter(p=>p.action==='project-list').length;
    panel.mesh={...panel.mesh,projects_revision:1};
    applySnapshot(panel,{mesh:panel.mesh});
    await until(()=>calls.filter(p=>p.action==='project-list').length>beforeRevision,'SSE 项目版本变化未触发读取');
    await new Promise(r=>setTimeout(r,0));
    check(!id('project-empty').hidden,'空项目列表缺少首次创建引导');
    const beforeRefresh=calls.filter(p=>p.action==='project-list').length;
    holdCatalog=true;
    for (let i=0;i<6;i++) id('project-refresh').click();
    await until(()=>releaseCatalog,'没有发起项目刷新');
    check(calls.filter(p=>p.action==='project-list').length===beforeRefresh+1,
        '连续刷新发起了重复的在途项目列表请求');
    holdCatalog=false;releaseCatalog();
    await until(()=>!id('project-refresh').disabled,'项目刷新完成后未恢复刷新按钮');
    id('project-empty-create').click();
    check(id('picker-mkdir').closest('dialog')===id('project-picker'),'新建文件夹未包含在选择器');
    id('picker-name').value='测试项目';
    id('picker-name').dispatchEvent(new Event('input'));
    await until(()=>!id('picker-mkdir').disabled,'不可新建文件夹');
    // Slow remote reads must not accumulate an unbounded queue while the
    // picker changes paths. Only the newest queued navigation should start.
    for(let i=0;i<7;i++) {
        id('picker-path').value='/queued/'+i;
        id('picker-jump').requestSubmit();
    }
    await until(()=>heldReads.size===2,'项目目录没有遵循每个视图的并发上限');
    check(heldReads.has('/queued/0') && heldReads.has('/queued/1'),'预期两个正在执行的目录请求');
    heldReads.get('/queued/0')(); heldReads.delete('/queued/0');
    await until(()=>heldReads.has('/queued/6'),'未派发最新目录选择');
    check(!calls.some(p=>p.action==='storage-browse' && /^\/queued\/[2-5]$/.test(p.location.path)),
        '已经被替换的目录请求仍占用查询槽位');
    heldReads.get('/queued/1')(); heldReads.delete('/queued/1');
    heldReads.get('/queued/6')(); heldReads.delete('/queued/6');
    await until(()=>id('picker-path').value==='/queued/6' && !id('picker-mkdir').disabled,'最新目录结果未生效');

    // A directory mutation during an in-flight verification must supersede
    // that verification; an unrelated source mutation must not duplicate it.
    deferPath='/changed'; delayedPath=null;
    id('picker-path').value=deferPath;id('picker-jump').requestSubmit();
    await until(()=>delayedPath,'未发起待失效的路径核验');
    const outdated=delayedPath; delayedPath=null;
    storageView.folderCreated({source:'local',path:'/changed'});
    check(id('picker-confirm').disabled,'目录变更后仍可登记旧路径');
    await until(()=>delayedPath,'目录变更后未重新核验');
    const replacement=delayedPath;
    outdated();await new Promise(r=>setTimeout(r,0));
    check(id('picker-confirm').disabled && id('picker-mkdir').disabled,'失效响应恢复了写操作');
    deferPath=null;replacement();
    await until(()=>!id('picker-confirm').disabled,'最新核验未恢复登记');
    deferPath='/unchanged';delayedPath=null;
    id('picker-path').value=deferPath;id('picker-jump').requestSubmit();
    await until(()=>delayedPath,'未发起无关目录读取');
    const unrelated=delayedPath;
    storageView.folderCreated({source:'peer/'+b,connection:'connection-b',path:'/'});
    id('picker-jump').requestSubmit();
    await new Promise(r=>setTimeout(r,0));
    check(calls.filter(p=>p.action==='storage-browse' && p.location.path==='/unchanged').length===1,
        '无关设备的目录失效破坏请求复用');
    deferPath=null;unrelated();
    await until(()=>!id('picker-mkdir').disabled,'无关设备变更中断了当前核验');
    deferPath='/unchanged';delayedPath=null;
    storageView.folderCreated({source:'local',path:'/unchanged'});
    check(id('picker-confirm').disabled,'已核验页面未随目录失效');
    await until(()=>delayedPath,'已核验页面变更后未自动刷新');
    deferPath=null;delayedPath();
    await until(()=>!id('picker-confirm').disabled,'变更后重新核验失败');

    deferPath='/slow';
    id('picker-path').value=deferPath;id('picker-jump').requestSubmit();
    await until(()=>delayedPath,'没有发出目录定位');
    id('picker-path').value='/new-draft';id('picker-path').dispatchEvent(new Event('input'));
    delayedPath();await new Promise(r=>setTimeout(r,0));
    check(id('picker-path').value==='/new-draft' && id('picker-confirm').disabled,'慢响应覆盖了正在输入的路径');
    id('picker-path').value='/work';id('picker-jump').requestSubmit();
    await until(()=>!id('picker-mkdir').disabled,'返回目录失败');
    id('picker-mkdir').click();
    check(id('project-name-dialog').open,'没有显示新文件夹名称输入框');
    id('project-name-value').value='new-folder';
    id('project-name-dialog').querySelector('button[value="save"]').click();
    await until(()=>id('picker-path').value==='/work/new-folder' && !id('picker-confirm').disabled,'未选中新建目录');
    check(!projects.length,'尚未确认就登记了目录');
    id('picker-confirm').click();
    await until(()=>id('picker-error').textContent.includes('模拟返回丢失'),'创建结果不确定时丢失原选择');
    id('picker-confirm').click();
    await until(()=>!id('project-picker').open && id('project-title').textContent==='测试项目','创建项目失败');
    check([...id('project-directories').querySelectorAll('button')].find(b=>b.textContent==='移除').disabled,
        '允许直接移除项目的最后一个目录');
    const filter = id('project-filter');
    filter.value='无匹配';filter.dispatchEvent(new Event('input'));
    check(!id('project-list').querySelector('button') && id('project-title').textContent==='测试项目','筛选改变了当前项目');
    filter.value='测试';filter.dispatchEvent(new Event('input'));
    check(id('project-list').querySelector('button').textContent.includes('1 台设备 · 1 个目录'),'项目侧栏缺少摘要');
    check(id('agent-project-form').closest('dialog') === null && !id('project-agent-dialog').hidden,'Agent 启动台没有常驻项目页');
    check(id('project-devices-online').textContent==='1 / 1','项目摘要未显示实际可用设备数');
    click(id('project-directories'),'＋ 添加目录');
    id('picker-device').value=b;
    id('picker-device').dispatchEvent(new Event('change'));
    await until(()=>id('picker-folders').textContent.includes('W:'),'未浏览远端盘符');
    check(id('picker-mkdir').disabled && id('picker-confirm').disabled,'虚拟根目录被当成了实际可写路径');
    id('picker-device').value=a;
    id('picker-device').dispatchEvent(new Event('change'));
    await until(()=>!id('picker-mkdir').disabled,'未返回本机目录');
    deferPath='/'; delayedPath=null;
    id('picker-device').value=b;
    id('picker-device').dispatchEvent(new Event('change'));
    check(id('picker-folders').textContent.includes('W:'),'重复打开时没有先显示已缓存的目录');
    check(id('picker-confirm').disabled && id('picker-mkdir').disabled,'将缓存预览当成了当前的路径核验结果');
    await until(()=>delayedPath,'缓存预览后未向设备核验当前目录');
    deferPath=null; delayedPath();
    await new Promise(r=>setTimeout(r,0));
    const drive=[...id('picker-folders').querySelectorAll('button')].find(b=>b.textContent.trim()==='W:');
    deferPath='/W:/'; delayedPath=null;
    drive.dispatchEvent(new Event('pointerenter'));
    await until(()=>delayedPath && calls.some(p=>p.action==='storage-browse' && p.project_directory && p.location.path==='/W:/'),
        '项目选择器没有复用目录悬停预读');
    drive.dispatchEvent(new Event('pointerleave'));
    const warmingReads=calls.filter(p=>p.action==='storage-browse' && p.location.path==='/W:/').length;
    click(id('picker-folders'),'W:');
    await new Promise(r=>setTimeout(r,0));
    check(calls.filter(p=>p.action==='storage-browse' && p.location.path==='/W:/').length===warmingReads,
        '点击正在预读的项目目录重复发起请求');
    check(id('picker-confirm').disabled,'预读尚未返回时允许登记目录');
    deferPath=null; delayedPath();
    await until(()=>!id('picker-confirm').disabled,'未选中远端目录');
    const previewChild=()=>[...id('picker-folders').querySelectorAll('button')]
        .find(button=>button.textContent.trim()==='子目录');
    deferPath='W:\\'; delayedPath=null;
    id('picker-jump').requestSubmit();
    await until(()=>delayedPath && previewChild(),'原生路径未显示已缓存的子目录预览');
    const browses=calls.filter(p=>p.action==='storage-browse').length;
    previewChild().click();
    check(previewChild()?.disabled && calls.filter(p=>p.action==='storage-browse').length===browses,
        '核验原生路径前可以从旧预览进入子目录');
    deferPath=null; delayedPath();
    await until(()=>previewChild() && !previewChild().disabled,'核验后未恢复子目录导航');

    deferPath='W:\\';delayedPath=null;
    storageView.folderCreated({source:'peer/'+b,connection:'connection-b',path:'/W:/'});
    check(id('picker-confirm').disabled,'远端目录失效后仍可登记');
    await until(()=>delayedPath,'已确认目录未以原生路径重新核验');
    const recheck=calls.filter(p=>p.action==='storage-browse' && p.project_directory).at(-1);
    check(recheck.location.native_path && recheck.location.path==='W:\\','自动刷新丢失用户选择的原生路径');
    deferPath=null;delayedPath();
    await until(()=>!id('picker-confirm').disabled,'远端目录重新核验失败');
    id('picker-confirm').click();
    await until(()=>!id('project-picker').open && id('project-directories').children.length===2,'目录没有按设备分组');
    check(projects[0].directories[1].path==='W:\\','SFTP 路径未转为设备原生路径');
    click(id('project-directories').children[1],'移除');
    check(id('confirm-dialog').open && id('confirm-impact').textContent.includes('W:\\'),'目录移除没有确认目标路径');
    id('confirm-dialog').close('cancel');
    await new Promise(r=>setTimeout(r,0));
    check(!calls.some(p=>p.action==='project-directory-remove'),'取消后仍移除了目录');
    deferPath='W:\\'; delayedPath=null;
    click(id('project-directories').children[1],'存储');
    const nextPage=()=>[...id('storage-panes').querySelectorAll('button')].find(c=>c.textContent==='下一页');
    await until(()=>delayedPath && nextPage(),'原生路径缓存未即时显示分页预览');
    check(nextPage().disabled,'尚未核验原生路径时允许使用缓存分页');
    check(id('storage-panes').querySelector('[aria-label="上一级"]').disabled,'尚未核验原生路径时允许返回父目录');
    nextPage().click();
    check(!calls.some(p=>p.action==='storage-browse' && p.after),'预览产生了未经核验的分页请求');
    deferPath=null; delayedPath();
    await until(()=>nextPage() && !nextPage().disabled,'核验完成后未恢复分页');
    click(id('storage-panes'),'下一页');
    await until(()=>calls.some(p=>p.action==='storage-browse' && p.after),'未取得文件浏览分页');
    const page=calls.find(p=>p.action==='storage-browse' && p.after);
    check(calls.some(p=>!p.project_directory && p.location?.native_path && p.location.path==='W:\\') &&
        page.location.path==='/W:/' && !page.location.native_path,'浏览器未在首屏转换原生路径或在分页时重复转换');
    click(tabs,'项目');
    click(id('project-directories').children[1],'终端');
    await until(()=>calls.some(p=>p.action==='terminal-attach'),'未连接到新终端');
    check(calls.some(p=>p.action==='terminal-new' && p.cwd==='W:\\' && p.endpoint===b && p.connection==='connection-b'),
        '终端丢失工作目录或选错执行设备');
    click(tabs,'项目');
    click(id('agent-project-kind'),'Claude Code');
    check(id('agent-project-task-label').hidden && id('agent-project-submit').textContent==='打开 Claude Code 协作台','Claude 模式仍展示 Codex 指令');
    id('agent-project-device').value=b;
    id('agent-project-device').dispatchEvent(new Event('change'));
    const sessions=id('agent-project-session');
    await until(()=>sessions.options.length===2,'未加载指定执行节点的原生会话');
    sessions.value='linked-session'; sessions.dispatchEvent(new Event('change'));
    check(id('agent-project-main').disabled && id('agent-project-main').value==='d1','恢复未保留原生会话目录');
    id('agent-project-form').requestSubmit();
    await until(()=>opened,'未打开 Claude 控制台');
    const url=new URL(opened);
    check(url.searchParams.get('project')==='native-route' && url.searchParams.get('session')==='linked-session','恢复了错误会话');
    const command=calls.find(p=>p.operation==='project-claude-open');
    check(command?.endpoint===b && command.connection==='connection-b' && command.params.project.project_id==='p' &&
        command.params.project.directory_id==='d1' && command.params.project.working_directory==='W:\\' &&
        command.params.project.member===members[1].member && command.params.project.incarnation===members[1].incarnation &&
        /^[a-f0-9]{24}$/.test(command.params.request_id),'Agent 目标身份或任务编号错误');
    check(id('agent-project-device').value===b,'丢失本机默认执行设备');
    click(id('agent-project-kind'),'Codex');
    check(!id('agent-project-task-label').hidden,'Codex 缺少任务输入');
    id('agent-project-task').value='合成任务';
    render();
    check(id('agent-project-task').value==='合成任务' && id('agent-project-device').value===b,'面板更新丢失任务草稿或执行设备');
    await until(()=>!id('agent-project-submit').disabled,'Codex 未取得主目录');
    id('agent-project-form').requestSubmit();
    const body=id('management-body');
    await until(()=>body.querySelector('.project-ticket') && !body.inert,'未回到执行节点任务面板');
    const submission=calls.find(p=>p.operation==='project-codex-submit');
    check(submission?.params.arguments.write && submission.params.arguments.approvals_reviewer==='auto_review' &&
        submission.params.project.incarnation===members[1].incarnation,'项目派单未绑定原成员或未使用原生自动审批');
    check(body.textContent.includes('合成输出'),'无法阅读 Codex 的回复');
    const form=body.querySelector('.project-ticket');
    form.querySelector('select').value='本目录';
    const reads=calls.filter(p=>p.operation==='codex-task-get').length;
    click(body,'刷新任务');
    await until(()=>calls.filter(p=>p.operation==='codex-task-get').length>reads,'没有刷新当前任务');
    await new Promise(r=>setTimeout(r,0));
    check(form.isConnected && form.querySelector('select').value==='本目录','刷新同一票据时清除了准备提交的回答');
    form.requestSubmit();
    await until(()=>answered && !body.querySelector('.project-ticket'),'无法回答执行节点的待办问题');
    id('management-close').click();
    await until(()=>!id('agent-project-submit').disabled,'未打开原主目录');
    projects[0].directories[1].path='W:\\moved';
    id('project-refresh').click();
    await until(()=>id('agent-project-submit').disabled && id('agent-project-device').value==='' &&
        id('agent-project-error').textContent.includes('重新选择'),'原主目录移动后仍可提交到旧路径');
    devices[1]={...devices[1],incarnation:'replacement'};
    panel.mesh.members[1]={...members[1],incarnation:'replacement'};
    projects[0].directories[1].active=false;
    id('project-refresh').click();
    await until(()=>id('project-directories').textContent.includes('原成员已离开'),'身份接替未保留原登记');
    const oldDirectory=id('project-directories').children[1];
    check([...oldDirectory.querySelectorAll('button')].filter(c=>['存储','终端'].includes(c.textContent)).every(c=>c.disabled),
        '旧目录错误指向替代设备');
    projects.push({id:'another',name:'另一个项目',directories:[{...projects[0].directories[0],id:'another-dir',path:'/another'}]});
    filter.value='';filter.dispatchEvent(new Event('input'));
    id('project-refresh').click();
    const projectButton=name=>[...id('project-list').querySelectorAll('button')].find(control=>control.title===name);
    await until(()=>projectButton('另一个项目'),'缺少并存的另一个项目');
    id('agent-project-device').value=a;
    id('agent-project-device').dispatchEvent(new Event('change'));
    await until(()=>!id('agent-project-submit').disabled,'原项目目录未就绪');
    holdSessions='p';
    id('project-refresh').click();
    id('agent-project-task').value='仅限第一个项目';
    await until(()=>releaseSessions,'没有发起原项目的会话请求');
    projectButton('另一个项目').click();
    await until(()=>!id('agent-project-submit').disabled,'新项目没有加载自己的工作目录');
    holdSessions=null;releaseSessions();await new Promise(r=>setTimeout(r,0));
    check(id('agent-project-task').value==='' && id('agent-project-main').value==='another-dir' &&
        id('agent-project-device').value===a && id('project-title').textContent==='另一个项目','旧项目请求覆盖了新项目的上下文');

    // The inline launcher allows navigation while the original operation is
    // pending. Finish that operation without replacing the new project's form.
    click(id('agent-project-kind'),'Claude Code');
    await until(()=>!id('agent-project-submit').disabled,'新项目 Claude 未就绪');
    opened=null;holdLaunch=true;releaseLaunch=null;
    id('agent-project-form').requestSubmit();
    await until(()=>releaseLaunch,'没有发起等待中的 Claude 打开请求');
    projectButton('测试项目').click();
    await until(()=>!id('agent-project-submit').disabled,'切换项目后未恢复主目录');
    id('agent-project-task').value='当前项目草稿';
    holdLaunch=false;releaseLaunch();
    await until(()=>opened,'切换项目后丢弃了已创建的 Claude 会话');
    check(id('project-title').textContent==='测试项目' && id('agent-project-task').value==='当前项目草稿',
        '完成原项目 Claude 请求覆盖了新项目的草稿');

    holdLaunch=true;releaseLaunch=null;
    id('toast-stack').replaceChildren();
    id('agent-project-form').requestSubmit();
    await until(()=>releaseLaunch,'没有发起等待中的 Codex 提交');
    projectButton('另一个项目').click();
    await until(()=>!id('agent-project-submit').disabled,'再次切换项目后未恢复主目录');
    click(id('agent-project-kind'),'Codex');
    id('agent-project-task').value='另一个项目的新草稿';
    holdLaunch=false;releaseLaunch();
    await until(()=>id('toast-stack').textContent.includes(task.id),'切换项目后遗漏已受理的 Codex 任务反馈');
    check(!id('management-dialog').open && id('project-title').textContent==='另一个项目' &&
        id('agent-project-task').value==='另一个项目的新草稿','原项目受理结果打断了当前项目');
    projects.splice(0,projects.length,{id:'second',name:'同一时间新增的项目',needs_directory:true,directories:[]});
    id('project-refresh').click();
    await until(()=>id('project-agent-dialog').hidden && id('project-title').textContent==='同一时间新增的项目',
        '已删除的项目对话框被重定向到了新选中的项目');
    check(id('project-summary').textContent.includes('目录已全部移除') && id('project-agent-dialog').hidden &&
        !id('project-detail').hidden && !id('project-add').disabled && !id('project-actions').hidden &&
        !id('project-remove').disabled, '空项目应允许补目录或删除，并暂停 Agent 启动');
}
test('项目选择器登记真实目录并在选定执行设备上恢复原生会话', t=>browserCheck(t,'nodes.html',exerciseProjects));

async function exerciseConsoleFeedback() {
    const id = key => document.getElementById(key);
    const check = (value, message) => { if (!value) throw Error(message); };
    const tick = ms => new Promise(resolve => setTimeout(resolve, ms));
    const panel = {local:{name:'反馈测试节点',platform:'linux',version:'fixture',capabilities:[]},
        peers:[],directory:[],storage_devices:[],csrf:'fixture'};
    window.fetch = async (_, options = {}) => {
        const action = options.body && JSON.parse(options.body).action;
        const value = !action ? panel : action === 'storage-cloud-summary' ? {remotes:[]}
            : action === 'storage-status' ? {jobs:[]} : {sources:[],available:true};
        return new Response(JSON.stringify(value));
    };
    window.EventSource = class { addEventListener() {} close() {} };
    let hidden = false;
    Object.defineProperty(document, 'hidden', {configurable:true,get:()=>hidden});
    await new Promise(resolve => document.addEventListener('DOMContentLoaded', resolve, {once:true}));
    await tick(0);

    const first = WeviarUI.confirm({title:'第一项操作'});
    id('confirm-accept').click();
    const second = WeviarUI.confirm({title:'第二项操作'});
    check(await first, '确认未返回成功');
    await tick(0);
    check(id('confirm-dialog').open && id('confirm-title').textContent === '第二项操作', '前一个 close 事件关闭了新确认框');
    check(await WeviarUI.confirm({title:'不能覆盖的操作'}) === false, '并发确认覆盖了当前确认框');
    id('confirm-dialog').querySelector('[value=cancel]').click();
    check(await second === false, '取消确认仍返回成功');

    // DOM order differs from the modal stack: the second-opened dialog was
    // inserted first. Existing feedback must follow the actual top layer.
    const upper = document.createElement('dialog'), lower = document.createElement('dialog');
    for (const [dialog, label] of [[upper,'上层'],[lower,'下层']]) {
        const button = document.createElement('button');
        button.textContent = label;
        dialog.append(button);
    }
    document.body.append(upper, lower);
    lower.showModal();
    WeviarUI.toast('弹窗中的通知', 'danger');
    const notice = id('toast-stack').lastElementChild;
    function visibleOnTop(message) {
        notice.style.pointerEvents = 'auto';
        const bounds = notice.getBoundingClientRect();
        const hit = document.elementFromPoint(bounds.x + bounds.width / 2, bounds.y + bounds.height / 2);
        notice.style.pointerEvents = '';
        check(hit === notice || notice.contains(hit), message);
    }
    visibleOnTop('通知被弹窗的背景遮罩遮挡');
    upper.showModal();
    await tick(0);
    visibleOnTop('已显示的通知未跟随新打开的顶层弹窗');
    upper.close();
    await tick(0);
    visibleOnTop('关闭顶层弹窗后通知仍留在已关闭的框中');
    lower.close();
    await tick(0);
    visibleOnTop('关闭全部弹窗后通知未回到正文');
    check(id('operation-message').getAttribute('aria-live') === 'polite', '移动通知丢失无障碍实时区域');
    upper.remove(); lower.remove();

    let executed = false;
    WeviarUI.setCommands(() => [
        {label:'a'.repeat(64),hint:'设备',run(){executed=true;}},
        {label:'节点管理',hint:'b'.repeat(64),run(){}}
    ]);
    id('btn-open-cmd').click();
    const dialog = id('command-dialog'), list = id('command-list'), input = id('command-query');
    check(innerWidth === 360 && dialog.open, '命令回归未在 360px 中打开');
    check(dialog.scrollWidth <= dialog.clientWidth + 1 && list.scrollWidth <= list.clientWidth + 1,
        '长设备标识或提示撑出了命令面板');
    for (const row of list.children) check(row.scrollWidth <= row.clientWidth + 1, '命令条目内容横向溢出');
    input.value = 'a'.repeat(16);
    input.dispatchEvent(new Event('input'));
    input.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter',bubbles:true}));
    check(executed && !dialog.open, '折行后无法筛选并执行命令');

    id('toast-stack').replaceChildren();
    WeviarUI.toast('可见时间测试');
    const timed = id('toast-stack').lastElementChild;
    await tick(600);
    hidden = true; document.dispatchEvent(new Event('visibilitychange'));
    WeviarUI.toast('后台返回的操作失败', 'danger');
    const error = id('toast-stack').lastElementChild;
    await tick(4200);
    check(timed.isConnected && error.isConnected, '后台期间通知继续倒计时');
    hidden = false; document.dispatchEvent(new Event('visibilitychange'));
    await tick(4000);
    check(!timed.isConnected && error.isConnected, '恢复可见后没有按剩余展示时间计时');
    await tick(4200);
    check(!error.isConnected, '后台产生的错误通知没有在展示后正常消失');
}
test('公共确认、命令面板及通知在窄屏、叠层和后台恢复时保持可用', t=>browserCheck(t,'nodes.html',exerciseConsoleFeedback,false,true));

async function exerciseMessages() {
    const ui = name => document.getElementById('messages-' + name);
    const tick = ms => new Promise(r=>setTimeout(r, ms));
    const check = (condition, title) => { if (!condition) throw Error(title); };
    const peer = {endpoint:'a'.repeat(64),member:'fixture',incarnation:'v1'};
    const owner = {endpoint:'desk',member:'desktop',incarnation:'v1'};
    const other = {...peer,endpoint:'b'.repeat(64)};
    const fixture = {enabled:true,owner,skipped:1,peers:[{name:'测试手机',id:peer.endpoint,connection:'one',member:peer,phone:true},
        {name:'备用机',id:other.endpoint,connection:'two',member:other,phone:true}],
        messages:[{id:'in',peer,read:false,time:Date.now(),item:{kind:'text',text:'<b>hello</b>'},incoming:true,delivery:'received'}]};
    const reads = [];
    const ref = {owner:peer,root:'outbox',grant_version:1,object_id:'opaque',version:'original'};
    fixture.messages.push({id:'pending',peer,incoming:true,read:false,time:Date.now(),delivery:'received',
        attachment:'interrupted',item:{kind:'files',files:[ref,ref]},files:[{name:'报告.pdf',phase:'error'},{phase:'interrupted'}]},
        {id:'other',peer:other,incoming:true,read:false,time:1,delivery:'received',item:{kind:'text',text:'其他会话'}});
    let sends=0, queries=0, sent, delayPicker = false, releasePicker;
    window.EventSource = class {addEventListener(){} close(){}};
    window.fetch = async (_,options={}) => {
        const p = JSON.parse(options.body || '{}');
        let result = {};
        if (!p.action) result = {local:{name:'Desk',platform:'linux',capabilities:[]},csrf:'fixture',peers:[],directory:[]};
        if (p.action === 'messages-list') result=fixture;
        if (p.action === 'messages-read') {
            check(p.owner.incarnation===owner.incarnation,'Read leaked to another owner');
            reads.push(p.item_id);
            if(p.item_id==='retry' && reads.filter(v=>v==='retry').length===1) throw Error('read failed');
            fixture.messages.find(row=>row.id===p.item_id).read=true;
            result={read:true};
        }
        if (p.action === 'storage-file-info') {
            check(p.location.connection==='one' && p.location.object.version==='original' && !p.location.path,'Wrong file reference');
            result={name:'截图.png',size:1234,version:'original'};
        }
        if (p.action === 'storage-sources') {
            if (delayPicker) await new Promise(resolve => { releasePicker = resolve; });
            result={sources:[{id:'local',path:'/fixtures',kind:'local',roots:['/','/fixtures']}]};
        }
        if (p.action === 'storage-browse') result={path:'/fixtures',entries:[{name:'photo.png',path:'/fixtures/photo.png'}]};
        if (p.action === 'messages-send') {
            sends++;sent=p;
            if (sends > 1) throw new Error('synthetic timeout');
            fixture.messages.push({id:p.request_id,peer,incoming:false,item:{kind:'files',text:p.text,files:[{}]},
                files:[{name:'photo.png'}],time:Date.now(),attachment:'pending',delivery:'received'});
        }
        if (p.action === 'messages-receipt') {
            check(p.request_id===sent.request_id && p.connection==='one','Wrong receipt binding');
            queries++;
            const row = fixture.messages.find(row=>row.id===p.request_id);
            row.attachment='complete';
            row.read=true;
        }
        return new Response(JSON.stringify(result),{status:200});
    };
    for(let i=0;i<80 && !document.querySelector('[data-key="messages"] button');i++)await tick(20);
    document.querySelector('[data-key="messages"] button').click();
    await tick(100);
    check(ui('warning').textContent.includes('1 条') && ui('send').disabled,'Missing skipped record or empty-send guard');
    const select = name => [...ui('nav').querySelectorAll('button')].find(b=>b.textContent.includes(name)).click();
    const type = value => {ui('input').value=value;ui('input').dispatchEvent(new Event('input'));};
    check(reads.join(',')==='in,pending' && ui('nav').querySelectorAll('.msg-unread').length===1,'Auto-read touched hidden conversation or missed active one');
    check(ui('feed').textContent.includes('报告.pdf') && ui('nav').textContent.includes('报告.pdf') &&
        !ui('feed').textContent.includes('个附件') && !ui('feed').textContent.includes('打开目录'),'Incomplete attachment lost its name or claimed a saved file');
    [...ui('feed').querySelectorAll('button')].find(b=>b.textContent==='查询文件名').click();
    await tick(60);
    check(ui('feed').textContent.includes('截图.png') && ui('feed').textContent.includes('接收中断'),'Metadata lookup changed the delivery state');
    type('草稿');
    delayPicker = true;
    ui('attach').click();
    await tick(80);
    select('备用机');
    releasePicker();
    await tick(80);
    check(!ui('picker').open && !ui('input').value,'Delayed picker or draft reached a different peer');
    delayPicker = false;
    select('测试手机');
    check(ui('input').value==='草稿','Lost per-member draft');
    check(ui('feed').textContent.includes('<b>hello</b>') && !ui('feed').querySelector('b'),'Text must not inject markup');
    check(reads.join(',')==='in,pending,other','Messages should be acknowledged once per visible conversation');
    await tick(80);
    check(ui('feed').textContent.includes('已读'),'Missing read confirmation');
    ui('attach').click();await tick(80);
    check(ui('roots').children.length===2,'Missing local drive picker');
    ui('entries').querySelector('button').click();
    type('测'.repeat(2800));
    check(ui('send').disabled && ui('size').textContent.includes('8 KiB'),'Ignored UTF-8 attachment caption limit');
    type('fixture');
    ui('send').click();await tick(100);
    check(sent.owner.incarnation === owner.incarnation,'Lost local ownership');
    check(sent.device===peer.endpoint && sent.files[0].path==='/fixtures/photo.png' && sent.text==='fixture','Wrong recipient or file');
    check(ui('feed').textContent.includes('准备接收'),'Premature file delivery');
    await tick(5000);
    check(sends===1 && queries===1 && ui('feed').textContent.includes('对端已保存 · 已读'),'Missing automatic receipt or duplicate send');
    type('测试超时');
    ui('send').click();await tick(100);
    const firstAttempt=sent.request_id;
    ui('send').click();await tick(100);
    check(sends===3 && sent.request_id===firstAttempt,'Retry created a duplicate journal slot');
    fixture.messages.push({id:'retry',peer,incoming:true,read:false,time:Date.now(),delivery:'received',item:{kind:'text',text:'新消息'}});
    ui('refresh').click();await tick(60);
    const retryRead = [...ui('feed').querySelectorAll('button')].find(b=>b.textContent==='重试标为已读');
    check(retryRead && ui('nav').querySelector('.msg-unread'),'Failed read was shown as successful');
    retryRead.click();await tick(60);
    check(!ui('nav').querySelector('.msg-unread') && reads.filter(v=>v==='retry').length===2,'Failed read did not recover');
    const offscreen = {id:'old',peer,incoming:true,read:false,time:1,delivery:'received',item:{kind:'text',text:'顶部未读'}};
    fixture.messages.unshift(offscreen);
    fixture.messages.splice(1,0,{...offscreen,id:'filler',read:true,item:{kind:'text',text:'长消息\n'.repeat(150)}});
    ui('refresh').click();await tick(90);
    check(!reads.includes('old'),'Offscreen message acknowledged');
    ui('feed').scrollTop=0;
    ui('feed').dispatchEvent(new Event('scroll'));
    await tick(60);
    check(reads.filter(id=>id==='old').length===1,'Scrolled message was not acknowledged');
    fixture.owner={...owner,incarnation:'v2'};
    ui('refresh').click();await tick(100);
    check(!ui('input').value,'Draft leaked across local memberships');
    const openPhone = ref => {
        applySnapshot({...snapshot, mesh:{members:[{...ref,native:true,name:'备用机'}]},
            peers:[{endpoint:ref.endpoint,connection:'two',result:{node:{platform:'android',capabilities:['content.receive']}}}]});
        selectDevice(ref.endpoint);
        document.getElementById('phone-message').click();
    };
    openPhone(other);
    await tick(100);
    check(ui('title').textContent==='备用机' && ui('feed').textContent.includes('其他会话'),'手机入口未打开指定设备的消息');
    openPhone({...other,incarnation:'v2'});
    await tick(100);
    check(ui('compose').hidden && !ui('feed').textContent.includes('其他会话'),'新成员错误复用了旧会话');
    check(document.documentElement.scrollWidth<=innerWidth+1,'Messages overflowed viewport');
}
test('消息页绑定设备并自动查询原文件回执，不重发',t=>browserCheck(t,'nodes.html',exerciseMessages));
test('消息页在窄屏保留可用的会话与发送操作',t=>browserCheck(t,'nodes.html',exerciseMessages,false,true));

async function exerciseAiRuntime() {
    const tick = () => new Promise(resolve=>setTimeout(resolve,80));
    const calls=[];
    let settings={active:'',profiles:[],revision:''};
    window.EventSource=class {addEventListener(){} close(){}};
    window.fetch=async (_,options={})=>{
        const p=JSON.parse(options.body||'{}');
        let result={};
        if (!p.action) result={local:{name:'Desk',platform:'linux',capabilities:[]},csrf:'fixture',peers:[],directory:[],ai_runtime:true};
        if (p.action==='weviar-ai') {
            calls.push(p);
            result={id:'one',sessions:[{id:'one',title:'会话'}],state:'WaitingModel',draft:'查询中',events:[]};
            if(p.op==='settings')result=settings;
            if(p.op==='models')result={models:['fixture-v1']};
            if(p.op==='probe')result={tools:true};
            if(p.op==='save') {
                if (p.profile.key!=='fixture-key' || p.profile.model!=='fixture-v1')throw Error('错误的模型配置');
                settings=result={active:'local',revision:'one',profiles:[{...p.profile,id:'local',key:undefined,has_key:true}]};
            }
        }
        return new Response(JSON.stringify(result));
    };
    await new Promise(resolve=>addEventListener('load',resolve));
    await tick();
    const click=s=>document.querySelector(s).click();
    click('#aiRuntime button');
    await tick();
    const config=document.querySelector('.ai-config');
    const input=k=>config.querySelector('[name='+k+']');
    if(!config.open || config.scrollWidth>config.clientWidth+1)throw Error('首次设置未显示或页面溢出');
    input('url').value='https://api.example.com/v1';
    input('key').value='fixture-key';
    click('.ai-config [data-act=models]');
    await tick();
    click('.ai-config [data-act=probe]');
    await tick();
    if(!config.textContent.includes('连接成功'))throw Error('连接测试未通过');
    click('.ai-config [data-act=save]');
    await tick();
    if(config.open)throw Error('未能保存设置');
    if(input('key').value)throw Error('未清除输入的密钥');
    if(!document.querySelector('.ai-profile').textContent.includes('fixture-v1'))throw Error('保存后未启用配置');
    document.querySelector('.ai-dialog textarea').value='查询设备';
    click('.ai-dialog [data-op=send]');
    await tick();
    if(!document.querySelector('.ai-log').textContent.includes('查询中')) throw Error('未展示流式响应');
    click('.ai-dialog [data-op=close]');
    await tick();
    click('#aiRuntime button');
    await tick();
    click('.ai-dialog [data-op=stop]');
    await tick();
    const stops=calls.filter(c=>c.op==='stop');
    if(stops.length!==1 || stops[0].session!=='one' || calls.filter(c=>c.op==='start').length!==1)
        throw Error('重新打开中控重复派单或停止了错误会话');
    click('.ai-dialog [data-op=close]');
    await tick();
    click('#local-settings');
    click('#settings-nav [data-category=ai]');
    click('#ai-configure');
    await tick();
    if(!config.open || input('key').value || input('model').value!=='fixture-v1') throw Error('本机设置未复用中控配置');
}
test('中控 AI 关闭重开不重复派单，停止指向原会话', t=>browserCheck(t,'nodes.html',exerciseAiRuntime));
test('中控 AI 窄屏可首次配置、测试、发送及从本机设置重开', t=>browserCheck(t,'nodes.html',exerciseAiRuntime,false,true));

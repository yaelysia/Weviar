const assert = require('node:assert/strict');
const {spawnSync} = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {pathToFileURL} = require('node:url');
const test = require('node:test');

async function exerciseNode() {
    const $id = id => document.getElementById(id);
    const shown = node => Boolean(node && node.offsetParent !== null);
    const find = (root, label) => [...root.querySelectorAll('button,a')].find(item => item.textContent.trim() === label);
    const clickText = (root, label) => {
        const button = find(root, label);
        if (!button || button.disabled || !shown(button)) throw Error('Missing enabled button: ' + label);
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
    const local = {name: 'Desk', platform: 'windows', version: '0.8.7', running: true, ssh_enabled: true, ssh_port: 22, ssh_public_key: 'ssh-ed25519 fixture', capabilities: caps};
    const peer = {endpoint: peerId, ssh_user: 'ubuntu', name: 'server', last_checked: new Date().toISOString(),
        last_seen: new Date().toISOString(), result: {route: 'direct', node: {name: 'Server', platform: 'linux', version: '0.8.7', capabilities: caps}, ssh_command: 'ssh -F fixture peer'}};
    const panel = {local, peers: [peer], directory: [{id: peerId, name: 'Server', platform: 'linux', capabilities: caps},
        {id: sharedId, name: 'Shared only', platform: 'darwin', capabilities: caps}], csrf: 'fixture', can_exit: true,
        mesh: {domain:'mesh',members:[{endpoint:peerId,incarnation:'v1',name:'Server',ssh_user:'ubuntu',applied:true}],migration_pending:[]},
        custom_name: 'Desk', update: {phase: 'idle'}, agent_skills: ['codex'],
        claude_discovery: {label: 'Claude Code 可用', message: 'fixture'}};
    const calls = [];
    let sessions = [{id: sessionId, pid: 24831, attached: false}];
    let listMode = 'deferred', finishFirstList, copied, opened, launchCommand = '', launched = false;
    let failReads = false, holdRead = false, rejectRead, eventStream;
    let rejectLoginChange = false, localRouteRead;
    window.EventSource = class {
        constructor() { this.handlers = {}; eventStream = this; }
        addEventListener(name, handler) { this.handlers[name] = handler; }
        send(name, value) { this.handlers[name]({data: JSON.stringify(value)}); }
        close() {}
    };
    const confirmAction = async label => {
        await until(() => $id('confirm-dialog').open, 'missing confirmation: ' + label);
        check($id('confirm-accept').textContent === label, '确认按钮没有写明动作：' + $id('confirm-accept').textContent);
        $id('confirm-accept').click();
    };
    window.open = () => ({closed: false, opener: null, location: {replace(url) { opened = url; }}, close() {}});
    Object.defineProperty(navigator, 'clipboard', {configurable: true, value: {
        async writeText(value) { copied = value; }
    }});
    function checkFits(container, rows) {
        const bounds = container.getBoundingClientRect();
        check(container.scrollWidth <= container.clientWidth + 1, rows + ' overflows at ' + innerWidth);
        for (const control of container.querySelectorAll(rows + ' :is(button, a)')) {
            const rect = control.getBoundingClientRect();
            check(rect.width > 0 && rect.left >= bounds.left - 1 && rect.right <= bounds.right + 1, control.textContent + ' clipped at ' + innerWidth);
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
            else if (p.action === 'terminal') value = {launched, ssh_command: launchCommand};
            else if (p.action === 'terminal-shells') value = {wsl_distributions:['Ubuntu','Debian'], persistent_wsl:true};
            else if (p.action === 'claude-open') value = {url: 'http://127.0.0.1:18776/'};
            else if (p.action === 'mesh-retire') { check(p.incarnation === 'v1' && p.endpoint === peerId, 'wrong retirement subject'); }
            else if (p.action === 'check') value = {accepted: true};
            else if (p.action === 'route-settings') {
                check(p.endpoint === 'local' && !p.connection,'代理地址被送往远端');
                if (!p.save && !localRouteRead) await new Promise(resolve=>{localRouteRead=resolve;});
                value = {proxy:p.save?p.proxy:'http://127.0.0.1:7890',mode:'auto'};
            }
            else if (p.action === 'node-manage') {
                check(p.endpoint === 'local', '没有管理能力的设备收到了管理请求');
                value = {status: {name: local.name, custom_name: panel.custom_name, version: local.version, running: true, update: {phase: 'idle'}, capabilities: caps},
                    'agent-info': {agents: []}}[p.operation];
                if (p.operation === 'rename') { local.name = panel.custom_name = p.params.name; value = {accepted: true}; }
            }
            else if (p.action === 'set-autostart') {
                check(Object.keys(p).length === 2 && typeof p.enabled === 'boolean', 'unexpected startup parameters');
                if (rejectLoginChange) return new Response(JSON.stringify({error:'启动项未保存'}), {status:400});
                panel.autostart = {enabled:p.enabled};
            }
            else if (p.action === 'disable') { local.ssh_enabled = false; }
            else if (p.action === 'enable') { local.ssh_enabled = true; local.ssh_port = p.ssh_port; }
            else if (p.action === 'exit-node') return new Response(JSON.stringify({error: '正在安装更新'}), {status: 400});
            else if (p.action === 'terminal-new') {
                const session = {id: secondId, pid: 25001, attached: false, wsl_distribution:p.wsl_distribution};
                sessions = [session, ...sessions]; value = {session};
            } else if (p.action === 'terminal-attach') value = {launched: false, ssh_command: 'ssh -F fixture peer attach ' + p.session_id};
            else if (p.action === 'terminal-close') sessions = sessions.filter(s => s.id !== p.session_id);
            else if (p.action !== 'refresh' && p.action !== 'recheck' && p.action !== 'storage-cloud-summary') throw Error('unexpected action ' + p.action);
        }
        return new Response(JSON.stringify(value));
    };
    await new Promise(resolve => document.addEventListener('DOMContentLoaded', resolve, {once:true}));
    await until(() => shown($id('home-view')), 'node snapshot not rendered');
    const nav = $id('workspace-tabs');
    check([...nav.children].map(row=>row.dataset.key).join(',')==='devices,agents,storage,projects,messages' && $id('main-nav').querySelector('.nav-ai').getAttribute('aria-current') === 'page',
        '中控不是默认首页，或者导航顺序不对');

    // 手机和电脑共用设备页，但不显示电脑才有的操作。
    const phone = {endpoint:sharedId, name:'手机', native_access:{protocol:1}, ssh_user:null,
        last_checked:new Date().toISOString(), result:null, error:'tls handshake eof'};
    const mobile = {...panel, directory:panel.directory.slice(0,1),peers:[peer,phone],
        mesh:{...panel.mesh,members:[...panel.mesh.members,{endpoint:sharedId,incarnation:'p1',name:'手机'}]}};
    eventStream.send('snapshot',mobile);
    clickText(nav, '设备');
    const table = $id('overview-devices'), tableRow = name => [...table.querySelectorAll('tr')].find(row => row.textContent.includes(name));
    check(location.hash === '#/devices' && shown($id('devices-all')) && !shown($id('device-one')), '「设备」没有先打开对比表');
    check(!shown($id('overview-warning')) && tableRow('手机').textContent.includes('离线'), '手机离线应只在表里写明');
    selectDevice(sharedId);
    const phonePage = $id('device-one');
    check(location.hash === '#/devices/' + sharedId && shown($id('device-check')) && !shown($id('device-terminal')) && !shown($id('device-tabs')) &&
        shown($id('device-away')) && !phonePage.innerText.includes('SSH'), '没有数据的手机误用了电脑布局');
    const reported = {platform:'android',device:{manufacturer:'示例',model:'Model A',os_version:'14',api_level:34},
        sampled_at_ms:Date.now(),battery:{percent:0,charging:false},network:{available:true,transports:['wifi','vpn'],validated:true},
        screen:{display_state:3,interactive:false,locked:true,physical_width_px:1080,physical_height_px:2400},
        capabilities:['android.screen.inspect','content.receive']};
    const capacity = {sampled_at:1,disks:[{scope:'internal_data',path:'/data',total:2147483648,available:1073741824,used:1073741824}]};
    eventStream.send('snapshot',{...mobile,peers:[peer,{...phone,connection:'p',error:null,result:{node:reported,resources:capacity,route:'native'}}],
        storage_devices:[{id:'peer/'+sharedId,object_storage:true,connection:'p'}]});
    check(['Model A','Android 14','0%','未在充电','Wi-Fi 和 VPN','息屏显示','已锁定','1 GiB'].every(v=>phonePage.innerText.includes(v)),
        '手机状态、锁屏或容量缺失：' + phonePage.innerText);
    check(!$id('phone-storage').disabled && shown($id('phone-control')) && $id('phone-resource-time').textContent.includes('更新于') &&
        !/SSH|显存|CPU|\/data/.test(phonePage.innerText), '手机页面残留桌面操作或资源时间错误');
    check(phonePage.scrollWidth <= phonePage.clientWidth+1, '手机详情横向溢出');
    eventStream.send('snapshot',{...mobile,peers:[peer,{...phone,last_node:reported,last_resources:capacity}]});
    check(shown($id('device-away')) && !shown($id('phone-main')) && !shown($id('device-terminal')), '离线手机仍显示旧状态');

    // 设备状态：只有近期结果才算在线，过期的资源和连接方式不能当成现在的。
    clickText(nav, '设备');
    const server = () => tableRow('Server');
    eventStream.send('snapshot',{...mobile,peers:[{...peer,result:null,error:'desktop failure'},{...phone,last_node:{platform:'android'},native_access:null}]});
    check(server().textContent.includes('离线') && !shown($id('overview-warning')), '电脑离线没有写在表里');
    eventStream.send('snapshot',{...mobile,mesh:{...mobile.mesh,migration_errors:{[sharedId]:'迁移异常'}}});
    check(shown($id('overview-warning')) && $id('overview-issues').textContent.includes('迁移异常'), '不应隐藏手机授权异常');
    const proof = {...peer, last_checked:'2000-01-01T00:00:00Z', result:{...peer.result},
        confirmed_at:new Date().toISOString(), confirmed_via:'messages', last_resources:{sampled_at:1}};
    eventStream.send('snapshot', {...panel, peers:[proof]});
    check(server().textContent.includes('在线') && server().classList.contains('stale-row'), '近期认证成功被旧检查覆盖，或者过期资源被当成现在的');
    eventStream.send('snapshot', {...panel, peers:[{...proof,confirmed_at:'2000-01-01T00:00:00Z'}]});
    check(server().textContent.includes('未确认'), '过期业务响应仍被当成在线');
    eventStream.send('snapshot', panel);

    // 连接中断和恢复。
    failReads = true;
    await load();
    const disconnected = () => $id('current-device').dataset.tone === 'error' && $id('summary').textContent.includes('连接中断');
    check(disconnected() && !$id('api-error').hidden, 'failed read did not indicate disconnection');
    clickText(nav, '设备');
    check(disconnected(), 'navigation presented stale data as a live connection');
    failReads = false;
    eventStream.send('patch', {local_resources: {sampled_at: Date.now() / 1000}});
    check($id('current-device').dataset.tone === 'good' && $id('summary').textContent.includes('2 台设备在线') && $id('api-error').hidden,
        'resource-only push did not restore the connection indicator');
    holdRead = true;
    const delayedRead = load();
    await until(() => rejectRead, 'delayed read was not started');
    eventStream.send('patch', {local_resources: {sampled_at: Date.now() / 1000}});
    holdRead = false;
    rejectRead(new TypeError('superseded read failed'));
    await delayedRead;
    check($id('current-device').dataset.tone === 'good' && $id('api-error').hidden, 'older read failure overrode a newer live update');

    // 主题、中控栏和键盘。
    $id('main-nav').querySelector('[data-key=settings]').click();
    const category = name => find($id('settings-nav'), name);
    category('外观与输入').click();
    const theme = mode => $id('theme-mode-seg').querySelector('[data-mode="' + mode + '"]');
    theme('light').click();
    check(document.documentElement.dataset.theme === 'light' && theme('light').getAttribute('aria-pressed') === 'true'
        && localStorage.getItem('weviar.console.theme') === 'light', 'theme preference lost');
    theme('dark').click();
    check(getComputedStyle(document.body).backgroundColor === 'rgb(17, 19, 23)', 'dark chrome did not use the theme palette');
    document.body.dispatchEvent(new KeyboardEvent('keydown', {key:'k', ctrlKey:true, bubbles:true}));
    const query = $id('command-query'), commandList = $id('command-list');
    check(document.activeElement === query && shown(commandList), 'keyboard command panel did not open');
    query.value = 'Server';
    query.dispatchEvent(new Event('input'));
    check([...commandList.children].every(row => row.textContent.includes('Server')), 'search included an unrelated target');
    query.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', bubbles:true}));
    check(!shown(commandList) && $id('device-title').textContent === 'Server', 'command did not select the matching peer');
    selectDevice(LOCAL, 'settings');
    await until(() => $id('management-body').querySelector('[aria-label="设备名称"]') && !$id('management-body').inert, '本机设置没有打开');
    const nameField = $id('management-body').querySelector('[aria-label="设备名称"]');
    nameField.focus();
    nameField.dispatchEvent(new KeyboardEvent('keydown', {key:'/', bubbles:true}));
    check(document.activeElement === nameField, 'slash shortcut intercepted text entry');
    const deviceTab = find(nav, '设备');
    deviceTab.focus(); deviceTab.click();
    check(deviceTab.isConnected && document.activeElement === deviceTab, 'workspace navigation discarded keyboard focus');
    check($id('devices').querySelectorAll('.device-button').length === 2, 'expected local and one mesh member');
    const device = name => [...$id('devices').querySelectorAll('.device-button')].find(row => row.querySelector('.device-label').textContent === name);
    check(!device('Shared only'), 'untrusted directory row offered as a member');
    const serverButton = device('Server');
    if (shown(serverButton)) {
        serverButton.focus(); serverButton.click();
        check(serverButton.isConnected && document.activeElement === serverButton && serverButton.getAttribute('aria-current') === 'page', 'device selection discarded keyboard focus');
    } else selectDevice(peerId);
    check($id('device-facts').textContent.includes('ubuntu') && $id('device-platform').textContent.includes('直连'), 'missing actual connection fields');
    check(!$id('connection-details').open, '诊断信息没有默认收起');
    $id('device-copy-facts').click();
    await until(() => copied?.includes('设备 ID：' + peerId), '没有复制完整的诊断信息');
    clickText($id('device-tabs'), '维护');
    check(shown($id('manage-away')) && !shown($id('management-panel')), '没有管理能力的设备仍显示管理面板');
    history.back();
    await until(() => shown($id('device-overview')), '后退没有回到概览');

    // 本机设置：改名、接入、登录启动和停止服务。
    selectDevice(LOCAL, 'settings');
    await until(() => !$id('management-body').inert && $id('management-body').querySelector('[aria-label="设备名称"]'), '没有读取本机设置');
    const manageTab = name => find($id('management-tabs'), name);
    $id('management-body').querySelector('[aria-label="设备名称"]').value = 'Desk renamed';
    manageTab('连接').click();
    check(shown($id('local-link')) && $id('local-port').disabled && shown($id('disable')), 'SSH settings lost backend state');
    const outlet=$id('management-body').querySelector('[aria-label="HTTP(S) 出口"]');
    await until(()=>localRouteRead,'本机线路读取未发起');
    check(outlet.disabled && find($id('management-body'),'保存出口').disabled,'初始设置未读取时允许写入');
    find($id('management-body'),'保存出口').click();
    check(!calls.some(p=>p.action==='route-settings'&&p.save),'读取前保存了空出口');
    localRouteRead();
    await until(()=>!outlet.disabled && outlet.value==='http://127.0.0.1:7890','本机线路设置未载入');
    outlet.value='http://127.0.0.1:8080';
    outlet.dispatchEvent(new Event('input'));
    clickText($id('management-body'),'保存出口');
    await until(()=>calls.some(p=>p.action==='route-settings'&&p.save&&p.proxy===outlet.value),'本机出口未保存');
    $id('disable').click();
    await confirmAction('暂停接入');
    await until(() => !operation && shown($id('enable')) && !$id('local-port').disabled, '暂停接入后仍不能改端口');
    $id('local-port').value = '2222';
    $id('local-link').requestSubmit();
    await until(() => calls.some(p => p.action === 'enable' && p.ssh_port === 2222) && !operation, '没有按新端口启用接入');
    manageTab('基本').click();
    await until(() => !$id('management-body').inert && $id('management-body').querySelector('[aria-label="设备名称"]')?.value === 'Desk renamed', 'switching categories discarded a draft');
    clickText($id('management-body'), '保存名称');
    await until(() => local.name === 'Desk renamed' && $id('device-title').textContent === 'Desk renamed' && !operation, 'rename not accepted');
    check(calls.some(p => p.operation === 'rename' && p.params.name === 'Desk renamed'), 'rename changed its API');

    // 成员：状态、打开设备、移出织域。
    $id('main-nav').querySelector('[data-key=settings]').click();
    category('织域成员').click();
    const memberRow = $id('members').querySelector('.member-row');
    check(memberRow.textContent.includes('Server') && memberRow.textContent.includes('ubuntu') && memberRow.textContent.includes('在线'), 'missing member status');
    checkFits($id('members'), '.member-row');
    check(shown($id('mesh-leave')) && !shown($id('mesh-enroll')), 'wrong membership lifecycle');
    memberRow.querySelector('a').click();
    check($id('device-title').textContent === 'Server', '成员没有打开自己的设备页');
    $id('retire-member').click();
    await confirmAction('移出织域');
    await until(() => calls.some(p => p.action === 'mesh-retire') && !operation, 'retirement not submitted');

    // Claude Code 协作台按能力开放。
    selectDevice(LOCAL, 'settings', 'agents');
    const ccButton = () => $id('settings-claude-action').querySelector('button');
    local.capabilities = caps.filter(cap => cap !== 'agent.claude-code.console');
    await load();
    check(ccButton().disabled && $id('settings-claude-console-note').textContent.includes('还不能用'), 'missing capability permits console launch');
    local.capabilities = caps;
    await load();
    check(!ccButton().disabled, 'available local console entry is disabled');
    ccButton().click();
    await until(() => opened === 'http://127.0.0.1:18776/' && !operation, 'local Claude console did not use returned URL');
    check(calls.filter(p => p.action === 'claude-open').length === 1
        && calls.find(p => p.action === 'claude-open').endpoint === 'local', 'settings launched wrong console');

    selectDevice(LOCAL, 'settings', 'node');
    check(!shown($id('autostart-row')), 'older node presented an unsupported startup toggle');
    panel.autostart = {enabled:false};
    eventStream.send('patch', {autostart:panel.autostart});
    const toggle = $id('autostart-toggle');
    check(shown(toggle) && !toggle.disabled && toggle.getAttribute('aria-checked') === 'false', 'missing login switch');
    check(toggle.getBoundingClientRect().right <= innerWidth, 'startup switch clipped');
    toggle.click();toggle.click();
    await until(()=>!operation && toggle.getAttribute('aria-checked') === 'true','enable did not persist');
    check(calls.filter(p=>p.action==='set-autostart').length===1, 'repeat click toggled twice');
    await load();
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
    $id('exit-node').click();
    await confirmAction('停止服务');
    await until(() => calls.some(p => p.action === 'exit-node') && !operation, 'service exit did not use original API');
    check($id('toast-stack').textContent.includes('正在安装更新') && shown($id('node-workspace')), 'failed exit did not preserve panel or explain failure');
    await load();
    check($id('toast-stack').textContent.includes('正在安装更新'), 'snapshot refresh swallowed the operation error');

    // SSH 终端：打不开窗口时给出命令，没有命令时不提供复制。
    selectDevice(peerId);
    await load();
    $id('device-terminal').click();
    await until(() => finishFirstList && shown($id('device-terminals')), '没有打开窗口时应转到终端页说明');
    const work = $id('work-sessions'), refresh = $id('terminal-refresh');
    check(work.textContent.includes('正在读取终端'), 'pending request not displayed as loading');
    check(!shown($id('work-command-panel')), 'unknown SSH command is treated as available');
    finishFirstList();
    await until(() => !operation && $id('work-message').textContent.includes('没能读取终端列表'), 'failed session list did not display error');
    check(!work.textContent.includes('正在读取'), 'failed request remained in loading state');
    launchCommand = 'ssh -F actual-fixture -tt peer';
    $id('device-terminal').click();
    await until(() => $id('work-command').value === launchCommand && !operation, 'terminal page did not return backend command');
    $id('copy-command').click();
    await until(() => copied === launchCommand, 'did not copy backend SSH command');
    launched = true;
    selectDevice(peerId);
    $id('device-terminal').click();
    await until(() => !operation && $id('toast-stack').textContent.includes('已在系统终端里打开'), '打开成功后没有提示');
    check(shown($id('device-overview')), '打开成功不应离开当前页');
    check(calls.filter(p => p.action === 'terminal').every(p => p.endpoint === peerId), 'terminal changed target device');

    // 持久终端：读取中、失败、空、旧结果要分得清。
    clickText($id('device-tabs'), '终端');
    listMode = 'empty'; refresh.click();
    await until(() => !operation && work.textContent.includes('还没有持久终端'), 'empty list not distinguished from failure');
    listMode = 'ready'; refresh.click();
    await until(() => work.querySelector('.session-row') && !operation, 'terminal session list missing');
    checkFits(work, '.session-row');
    listMode = 'error'; refresh.click();
    await until(() => !operation && $id('work-message').textContent.includes('上次的结果'), 'refresh failure lost stale-result indication');
    check(work.querySelector('.session-row'), 'refresh failure discarded prior list');
    listMode = 'ready'; refresh.click();
    await until(() => !operation && !$id('work-message').textContent.includes('没能读取'), 'retry did not clear list error');
    check(work.textContent.includes('24831'), 'PID was not rendered from backend');
    const row = id => work.querySelector('[data-session="' + id + '"]');
    clickText(row(sessionId), '接回');
    await until(() => $id('work-command').value.includes(sessionId) && !operation, 'attach did not return the backend command');
    check(calls.some(p => p.action === 'terminal-attach' && p.endpoint === peerId && p.session_id === sessionId), 'wrong selected session');
    $id('terminal-new').click();
    await until(() => row(secondId) && calls.some(p => p.action === 'terminal-attach' && p.session_id === secondId) && !operation, 'new terminal did not auto-attach');
    clickText(row(secondId), '结束');
    await confirmAction('结束终端');
    await until(() => !row(secondId) && !operation, 'close did not remove the selected session');
    check(calls.some(p => p.action === 'terminal-close' && p.session_id === secondId), 'closed the wrong session');
    peer.result.node.platform = 'windows';
    peer.result.node.capabilities = [...caps, 'terminal.wsl.v1'];
    await load();
    const shellDialog = $id('terminal-shell-dialog'), shellSelect = $id('terminal-shell-select');
    $id('terminal-new').click();
    await until(() => shellDialog.open, 'WSL choice missing for persistent terminal');
    check(shellSelect.value === '' && [...shellSelect.options].map(o => o.value).join(',') === ',Ubuntu,Debian', 'terminal picker did not offer native and both WSL choices');
    shellSelect.value = 'Debian';
    clickText(shellDialog, '打开终端');
    await until(() => !operation && work.textContent.includes('WSL Debian'), 'new WSL session missing from list');
    check(calls.some(p => p.action === 'terminal-new' && p.endpoint === peerId && p.wsl_distribution === 'Debian'), 'persistent launch lost chosen distro');
    $id('device-terminal').click();
    await until(() => shellDialog.open, 'WSL choice missing for SSH terminal');
    shellSelect.value = 'Ubuntu';
    clickText(shellDialog, '打开终端');
    await until(() => !operation && calls.some(p => p.action === 'terminal' && p.wsl_distribution === 'Ubuntu'), 'SSH launch lost chosen distro');
    const terminalCount = calls.filter(p => p.action === 'terminal').length;
    $id('device-terminal').click();
    await until(() => shellDialog.open, 'terminal picker did not reopen');
    clickText(shellDialog, '打开终端');
    await until(() => !operation && calls.filter(p => p.action === 'terminal').length === terminalCount + 1, 'native choice did not open');
    check(calls.filter(p => p.action === 'terminal').at(-1).wsl_distribution === undefined, 'native choice carried a WSL distro');
    check(document.documentElement.scrollWidth <= innerWidth, '页面横向溢出');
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
        for(let n=0;n<500;n++){if(check())return;await new Promise(resolve=>setTimeout(resolve,10))}
        throw Error('刷新会话等待超时 '+JSON.stringify({restored:Boolean(restored),ready:chat?.ready,
            pending:chat?.pending.length,busy:chat?.busy,visibility:document.visibilityState,
            status:$('terminal-status').textContent,error:$('error').textContent}));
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
                {id:'g1',kind:'github',text:'织域通知。后台任务已结束。\n'+JSON.stringify({task:{id:'t'},phase:'error',command:'make <b>test</b>'})},
                {id:'g2',kind:'github',text:'织域通知。合并。\n'+JSON.stringify({notices:[{watch_id:'w',purpose:'',repo:'test/repo',event:'issues',
                    events:[{action:'opened',issue:{number:8}},{action:'closed',issue:{number:9}}]},{task:{id:'t'},phase:'complete',command:'build'}]})},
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
    const notices=[...byId('messages').querySelectorAll('.native-notice')].map(item=>item.textContent);
    if(notices[2]!=='后台任务 · 失败 · make <b>test</b>'||!notices[3].startsWith('通知 · 合并 3 条')||
        !notices[3].includes('Issue #9 · 关闭')||!notices[3].endsWith('后台任务 · 已完成 · build'))throw Error('合并通知或任务通知显示错误：'+notices.join('|'));
    if(notices.length!==4||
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
    let releaseSlowConfig,holdStatus=false,releaseStatus,holdRoute=false,releaseRoute;
    const $id = id => document.getElementById(id);
    const check = (condition, message) => { if (!condition) throw Error(message); };
    const until = async (condition, message) => {
        for (let i=0;i<400;i++){if(condition())return;await new Promise(r=>setTimeout(r,10));}
        throw Error(message);
    };
    const click = (root,name) => {
        const b=[...root.querySelectorAll('button,a')].find(b=>b.textContent.trim()===name);
        check(b&&!b.disabled,'Missing enabled '+name);b.click();
    };
    const endpoint='a'.repeat(64), shared='b'.repeat(64);
    const caps=['node.management.v1','terminal.ssh'];
    const toolRegistry={revision:0,tools:[]};
    const local={name:'Local',version:'0.8.10',platform:'linux',capabilities:caps};
    const remote={name:'Remote',version:'0.8.10',platform:'linux',capabilities:[...caps,'node.external-tools.v1'],control_version:1};
    const panel={local,csrf:'fixture',mesh:{domain:'mesh',members:[{endpoint,incarnation:'v1',name:'Remote',applied:true}],migration_pending:[]},directory:[{id:endpoint,...remote},{id:shared,name:'Shared',platform:'linux',capabilities:caps}],
        storage_devices:[{id:'peer/'+endpoint,kind:'peer',connection:'pair-1'}],
        peers:[{endpoint,ssh_user:'alice',result:{node:remote,route:'direct'},last_checked:new Date().toISOString()}]};
    const calls=[];
    let failNetwork=false, releaseLookups=0, serverConnection='pair-1', cliReads=0;
    let holdProcess=false, releaseProcess, processSample=1, processCpu=3, processWarning='采样暂时失败，保留上次结果';
    async function decide(accept,label) {
        const confirm = $id('confirm-dialog');
        await until(() => confirm.open, '缺少危险操作确认');
        check($id('confirm-description').textContent.includes('Remote') || $id('confirm-description').textContent.includes('Renamed'), '确认框未显示目标');
        check(!label||$id('confirm-accept').textContent===label,'确认按钮没有写明动作：'+$id('confirm-accept').textContent);
        confirm.querySelector(accept ? '#confirm-accept' : '[value="cancel"]').click();
        await until(() => !confirm.open, '确认框未关闭');
    }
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
            else if(p.action==='route-settings'||p.action==='route-probe'){
                check(p.endpoint===endpoint&&p.connection===serverConnection,'线路请求没有绑定当前设备');
                calls.push(p);
                if(p.action==='route-settings'&&!p.save&&holdRoute)await new Promise(resolve=>{releaseRoute=resolve;});
                if(p.action==='route-probe'&&p.path==='member')
                    return new Response(JSON.stringify({error:'没有可用中转'}),{status:503});
                value=p.action==='route-probe'?{path:p.path,ms:42,reused:false,at:1700000000}:
                    {mode:p.mode||'auto',last:{path:'direct',ms:5019,handshake_ms:19,reason:'首选代理超时',reused:true,at:1700000000}};
            }
            else if(p.action==='node-manage'){
                calls.push(p);
                check([endpoint,'local'].includes(p.endpoint),'Unpaired target used');
                if(p.endpoint!== 'local' && p.connection!==serverConnection)
                    return new Response(JSON.stringify({error:'设备配对已变化'}),{status:409});
                const target=p.endpoint===endpoint?remote:local;
                value={accepted:true};
                if(p.operation==='config' && !releaseSlowConfig)
                    await new Promise(resolve=>{releaseSlowConfig=resolve;});
                if(p.operation==='status'){
                    if(holdStatus)await new Promise(resolve=>{releaseStatus=resolve;});
                    value={...target,arch:'linux-x86_64',custom_name:target.name,owner:'alice',running:true,update:{phase:'available',latest:'0.8.11'}};
                }
                if(p.operation==='rename')target.name=p.params.name;
                if(p.operation.startsWith('external-tools-')){
                    check(p.endpoint===endpoint,'External-tool request went to wrong device');
                    if(p.operation==='external-tools-list')value={...toolRegistry,total:toolRegistry.tools.length,next_cursor:null};
                    else {
                        check(p.params.revision===toolRegistry.revision,'Lost registry revision');
                        if(p.operation==='external-tools-put'){
                            const tool=p.params.tool;
                            toolRegistry.tools=toolRegistry.tools.filter(e=>e.tool.id!==tool.id);
                            toolRegistry.tools.push({tool,updated_at:1700000000,availability_reported_at:1700000000});
                        } else if(p.operation==='external-tools-remove')toolRegistry.tools=toolRegistry.tools.filter(e=>e.tool.id!==p.params.id);
                        else throw Error('Unexpected registry action');
                        toolRegistry.revision++;
                    }
                }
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
    await until(()=>!$id('home-view').hidden,'No node panel');
    click($id('workspace-tabs'),'设备');
    const choose=name=>[...$id('devices').querySelectorAll('.device-button')].find(b=>b.querySelector('.device-label').textContent===name).click();
    check(!$id('devices').textContent.includes('Shared'), 'Discovery-only row offered as member');
    choose('Remote');
    click($id('device-tabs'),'设置');
    const dialog=$id('device-manage'),body=$id('management-body'),tabs=$id('management-tabs');
    const nameField=()=>body.querySelector('[aria-label="设备名称"]');
    await until(()=>!body.inert&&nameField(),'No remote status');
    check([...tabs.children].map(b=>b.textContent).join()==='基本,Agent,外部工具,连接'&&location.hash.endsWith('/settings'),'设置分类不完整');
    remote.copying=true;
    click(dialog,'刷新');
    await until(()=>!body.inert&&body.textContent.includes('正在复制文件'),'Copy interlock not shown');
    const buttonNamed=name=>[...body.querySelectorAll('button')].find(b=>b.textContent===name);
    check(buttonNamed('重启织域').disabled && buttonNamed('安装 0.8.11').disabled &&
        !buttonNamed('检查更新').disabled,'Copy must block install and restart while still allowing a version check');
    remote.copying=false;
    click(dialog,'刷新');
    await until(()=>!body.inert&&!buttonNamed('重启织域').disabled,'Restart did not unlock');
    nameField().value='Renamed';
    click(body,'保存名称');
    await until(()=>remote.name==='Renamed'&&$id('device-title').textContent==='Renamed'&&!body.inert,'Remote rename not displayed');
    check(local.name==='Local','Renamed the controller instead of the remote');
    const tab=async(group,name,text)=>{
        await until(()=>!body.inert,'Prior operation did not finish');
        click($id('device-tabs'),group);
        await until(()=>!body.inert,'Prior page did not finish');
        click(tabs,name);
        await until(()=>!body.inert&&body.textContent.includes(text),'Missing '+name);
    };
    await tab('设置','外部工具','登记外部工具');
    const form=body.querySelector('details');form.open=true;
    const input=(name)=>form.querySelector('[aria-label="'+name+' (新登记)"]');
    input('工具 ID').value='fixture-cli';
    input('名称').value='<b>Fixture</b>';
    input('用途').value='browser discovery';
    input('调用说明').value='fixture --help';
    input('Skill 位置（可选）').value='skills/fixture/SKILL.md';
    click(form,'登记');
    await until(()=>!body.inert&&body.textContent.includes('<b>Fixture</b>'),'Registry insert did not render');
    check(!body.querySelector('summary b'),'Tool metadata was interpreted as HTML');
    check(body.textContent.includes(WeviarUI.when(1700000000000)),'外部工具登记时间的秒/毫秒单位错误');
    check(toolRegistry.tools[0].tool.skill==='skills/fixture/SKILL.md','Skill location was lost');
    const existing=body.querySelector('details');existing.open=true;
    existing.querySelector('[aria-label="版本（可选） (fixture-cli)"]').value='2';
    click(existing,'保存');
    await until(()=>!body.inert&&toolRegistry.revision===2,'Registry edit did not persist');
    const updated=body.querySelector('details');updated.open=true;
    click(updated,'移除登记');
    await decide(true,'移除登记');
    await until(()=>!body.inert&&toolRegistry.revision===3&&toolRegistry.tools.length===0,'Registry removal did not persist');
    await tab('设置','基本','设备名称');
    const statusReads=()=>calls.filter(c=>c.operation==='status').length;
    const beforeReturn=statusReads();
    nameField().value='未提交名称';
    holdRoute=true;
    click(tabs,'连接');
    await until(()=>releaseSlowConfig&&releaseRoute,'没有发起配置读取');
    check(buttonNamed('优先代理')?.disabled,'读取前允许更改线路策略');
    buttonNamed('优先代理').click();
    check(!calls.some(x=>x.action==='route-settings'&&x.save),'读取前改变线路策略');
    holdRoute=false;releaseRoute();
    await until(()=>!body.inert&&body.textContent.includes('5019 ms'),'远端端口阻塞了本机线路设置');
    check(body.textContent.includes('握手 19 ms')&&body.textContent.includes('首选代理超时'),'线路回退遗漏握手时间或首选失败原因');
    click(body,'优先代理');
    await until(()=>calls.some(x=>x.action==='route-settings'&&x.save&&x.mode==='proxy'),'没有保存目标线路');
    click(body,'测试四条线路');
    await until(()=>body.textContent.includes('没有可用中转')&&body.textContent.includes('42 ms'),'某条线路失败阻塞了其他结果');
    check(new Set(calls.filter(x=>x.action==='route-probe').map(x=>x.path)).size===4&&body.textContent.includes('19 ms'),'线路测试覆盖实际结果或漏测');
    click(tabs,'基本');
    await until(()=>!body.inert && nameField(),'慢请求阻塞了切换');
    check(statusReads()===beforeReturn && nameField().value==='未提交名称','返回节点页重复读取或丢失草稿');
    releaseSlowConfig();
    await new Promise(resolve=>setTimeout(resolve,20));
    check(nameField(),'迟到的配置覆盖了当前页');
    await tab('设置','连接','更改端口');
    const realNow=Date.now;
    Date.now=()=>realNow()+20000;
    holdStatus=true;
    click(tabs,'基本');
    await until(()=>releaseStatus,'过期节点信息没有重新核验');
    check(body.inert && nameField()?.value==='未提交名称','过期重查期间没有保留上次内容或开放了旧操作');
    click(tabs,'连接');
    await until(()=>!body.inert,'慢请求无法切走');
    click(tabs,'基本');
    await new Promise(resolve=>setTimeout(resolve,20));
    check(statusReads()===beforeReturn+1,'返回时重复发起未完成的状态请求');
    holdStatus=false;
    releaseStatus();
    await until(()=>!body.inert && nameField()?.value==='未提交名称','刷新覆盖了名称草稿');
    Date.now=realNow;
    // 改端口会断开连接，先确认，取消时不发出请求。
    await tab('设置','连接','更改端口');
    click(body,'更改端口');
    await decide(false,'更改 SSH 端口');
    check(!calls.some(p=>p.operation==='receiver-port'),'取消后仍更改了端口');
    await tab('设置','Agent','Codex');
    check(!body.textContent.includes('codex 1.0')&&body.textContent.includes('1.0'),'版本号没有去掉重复的名称');
    check(body.textContent.includes('控制台启动失败') && body.textContent.includes('系统错误 10013'),'未显示执行节点的具体失败原因');
    click(body,'重新检测');
    await until(()=>body.textContent.includes('控制台实例已更换'),'重新检测后没有更新诊断');
    click(body,'下载并安装');
    await decide(false);
    check(!calls.some(p=>p.operation==='agent-cli'),'取消 SDK 下载后仍发出了请求');
    click(body,'下载并安装');
    await decide(true,'安装 Claude Agent SDK');
    await until(()=>!body.inert && !buttonNamed('下载并安装'),'SDK 状态未复检');
    check(!body.textContent.includes('控制台实例已更换'),'恢复后仍显示过期的检测错误');
    const sdkJobs=calls.filter(p=>p.operation==='agent-cli');
    check(sdkJobs.length===1 && sdkJobs[0].params.agent==='claude-code' && sdkJobs[0].endpoint===endpoint,
        'SDK 安装未绑定原设备或重复执行');
    const notice=()=>$id('management-message').textContent;
    click(body,'更新');
    await decide(true,'更新 Claude Code');
    await until(()=>notice().includes('已用 9 秒'),'更新没有显示耗时');
    check(buttonNamed('正在处理…')?.disabled,'更新期间仍能重复提交');
    await until(()=>notice().includes('自动再查'),'丢失更新进度后未提示重查');
    await until(()=>notice().includes('更新已完成')&&notice().includes('2.0.2'),'未自动显示更新结果与新版本');
    check(cliReads===3&&calls.filter(p=>p.operation==='agent-cli').length===2,'重查时重复提交更新');
    click(body,'更新');
    await decide(true);
    await until(()=>notice().includes('下载失败')&&!buttonNamed('更新').disabled,'更新失败后没有显示原因并恢复操作');
    await tab('维护','进程','worker');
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
    check($id('confirm-description').textContent.includes('worker（42）'),'确认框没有写明进程');
    await decide(false,'结束进程');
    check(!calls.some(p=>p.operation==='process-terminate'),'取消确认后仍执行了操作');
    // Polling preserves a draft filter and continues to update process measurements.
    const search=body.querySelector('[aria-label="进程名称或编号"]');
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
    click(dialog,'刷新');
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
    await tab('维护','电源','重启设备');click(body,'重启设备');await decide(true,'重启设备');
    await until(()=>!body.inert&&calls.some(p=>p.operation==='power-action'),'Power operation missing');
    failNetwork=true;click(tabs,'网络');
    await until(()=>!body.inert&&$id('management-message').textContent.includes('无法读取网络'),'Network error not shown');
    check(!body.textContent.includes('重启设备'),'Power controls remained active on the failed network tab');
    failNetwork=false;click(dialog,'刷新');
    await until(()=>!body.inert&&body.textContent.includes('eth0'),'Network retry failed');
    await tab('维护','环境','git 2.56');
    await tab('维护','日志','remote log');
    check(calls.every(p=>p.endpoint===endpoint),'Management escaped its selected node');
    const stop=calls.find(p=>p.operation==='process-terminate');
    check(stop.params.pid===42&&stop.params.identity==='fixture-process','Lost process identity');
    // The peer can reject the old generation before a panel refresh reports it.
    serverConnection='pair-2';
    const priorCalls=calls.length;
    click(dialog,'刷新');
    await until(()=>!body.inert&&$id('management-message').textContent.includes('设备配对已变化'),'Stale management request was not rejected');
    check(calls.length===priorCalls+1&&calls.at(-1).connection==='pair-1','Dialog lost original pairing identity');
    // 新快照带来新的连接时，旧面板先作废，再用新连接重新读取。
    panel.storage_devices[0].connection=serverConnection;
    await load();
    await until(()=>!body.inert&&body.textContent.includes('remote log'),'连接变化后没有用新连接重新读取');
    check(calls.slice(priorCalls+1).every(p=>p.connection==='pair-2'),'面板继续使用旧连接');
    const beforeBatch=calls.length;
    click($id('workspace-tabs'),'设备');$id('manage-batch').click();
    check(!$id('devices-batch').hidden&&body.querySelectorAll('input[type=checkbox]').length===2,'Batch must contain local and paired target only');
    await until(()=>!body.inert,'Batch did not read current node status');
    click(body,'全选');click(body,'检查更新');
    await until(()=>!body.inert&&buttonNamed('更新选中的设备')?.disabled===false,'Batch release did not match the nodes');
    check(releaseLookups===1&&!calls.some(p=>p.operation==='update-check'),'Each node performed its own release lookup');
    check(calls.slice(beforeBatch).some(p=>p.endpoint===endpoint&&p.operation==='status'&&p.connection==='pair-2'),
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
    const harness = '<script>const testErrors=[];window.addEventListener("error",e=>testErrors.push(e.message||"asset error"));window.addEventListener("unhandledrejection",e=>testErrors.push(String(e.reason)));function report(value){if(window.reportReload)return window.reportReload(value);document.body.textContent=value;if(parent!==window)parent.postMessage(value,"*");}('+exercise.toString()+')().then(()=>report(testErrors.length?"CONSOLE_FAIL "+testErrors.join(";"):"CONSOLE_PASS"),e=>report("CONSOLE_FAIL "+e.stack+" "+testErrors.join(";")));</script>';
    let page = path.join(dir,'index.html');
    fs.writeFileSync(page,html.replace('<head>','<head>'+harness));
    if (exercise === exerciseClaudeReload) {
        // Chrome's virtual clock can expire while a real reload is still committing.
        const result = spawnSync(process.execPath,[path.join(root,'tools/test-node-browser.cjs'),'--console-reload',page],
            {encoding:'utf8',timeout:35000,env:{...process.env,CHROME_BIN:chrome}});
        assert.ifError(result.error);
        assert.equal(result.status,0,result.stderr);
        return;
    }
    if (narrow) {
        const child = pathToFileURL(page).href;
        page = path.join(dir,'viewport.html');
        // Headless Chrome enforces a minimum outer window width. An iframe
        // gives the actual application a measured 360px layout viewport.
        fs.writeFileSync(page, '<!doctype html><body><iframe id="viewport" width="360" height="860" style="border:0" src="'+child+'"></iframe><script>addEventListener("message",e=>{if(e.source===document.getElementById("viewport").contentWindow)document.body.textContent=e.data;});</script></body>');
    }
    const {stdout,stderr,status,error} = spawnSync(chrome,['--headless','--no-sandbox','--disable-gpu','--disable-dev-shm-usage','--force-prefers-reduced-motion',
        '--window-size=1440,960','--user-data-dir='+path.join(dir,'profile'),'--virtual-time-budget='+(exercise===exerciseAiRuntime?60000:14000),'--dump-dom',pathToFileURL(page).href],
        {encoding:'utf8',timeout:35000});
    assert.ifError(error);assert.equal(status,0,stderr);
    assert.match(stdout.slice(stdout.lastIndexOf('<body')), /CONSOLE_PASS<\/body>/);
}
test('unified node workspace keeps existing operations and selected terminal identity', t=>browserCheck(t,'nodes.html',exerciseNode));

async function exerciseCodex() {
    const get = name => document.getElementById('agents-'+name);
    const shown = node => Boolean(node && node.offsetParent !== null);
    const check = (ok,msg)=>{ if(!ok) throw Error(msg); };
    const until = async (fn,why='')=>{
        for(let i=0;i<150;i++) { if(fn()) return; await new Promise(r=>setTimeout(r,20)); }
        throw Error('等待 Codex 界面超时 '+why+' '+get('status')?.textContent+' '+get('notice')?.textContent);
    };
    const press=(root,label)=>{
        const control=[...root.querySelectorAll('button,a')].find(b=>b.textContent.trim()===label);
        check(control&&!control.disabled&&shown(control),'找不到可用的按钮：'+label);
        control.click();
    };
    const caps=['agent.codex.owned.v1','agent.codex.delegate','agent.codex.history.v1','terminal.background.v1','agent.codex.limits.v1','project.agent.mcp.v1','agent.panel.v1'];
    const endpoint='b'.repeat(64);
    const panel={local:{name:'fixture',platform:'linux',version:'1',running:true,ssh_account:'test',capabilities:caps},csrf:'fixture',directory:[],
        peers:[{endpoint,connection:'remote',ssh_user:'other',last_checked:new Date().toISOString(),name:'old',result:{node:{platform:'linux',capabilities:[]}}}]};
    const thread={thread_id:'01234567-89ab-cdef-0123-456789abcdef',workspace:'/fixture',title:'<b>原生会话</b>',updated_at:Date.now()/1000};
    // Use yesterday at local noon. Subtracting 25 hours crosses two dates just after midnight.
    const yesterday = new Date(thread.updated_at * 1000);
    yesterday.setHours(12, 0, 0, 0);
    yesterday.setDate(yesterday.getDate() - 1);
    const local='a'.repeat(64), member={endpoint:local,member:'self',incarnation:'current',local:true,name:'Desk'};
    const device={...member,device_id:local,device_name:'Desk',available:true};
    panel.mesh={domain:'mesh',members:[member,{endpoint,member:'other',incarnation:'remote',name:'old',applied:true}]};
    panel.directory_self=local;
    panel.storage_devices=[{id:'local',kind:'local',path:'/folder',platform:'linux'}];
    const calls=[], jobs=[];
    let connected=false, record, releaseModels, releaseHistory, holdHistory=false, lag=false, holdList=false, releaseList, git=true, lost=true;
    let interrupted=false;
    window.EventSource=class {addEventListener(){} close(){}};
    window.fetch=async(_,options={})=>{
        const p=options.body && JSON.parse(options.body);
        let data=panel;
        if(p?.action==='agent-codex') {
            const a=p.arguments;
            calls.push(p);
            if(p.id==='agent.codex.limits') data={windows:[{name:'codex',minutes:10080,used_percent:24,resets_at:1798327175}]};
            if(p.id==='agent.codex.sessions'){
                if(holdList)await new Promise(resolve=>{releaseList=resolve;});
                data={owner_account:'test',sessions:a.archived?[{...thread,thread_id:'gone',title:'已归档的会话'}]:a.query?[{...thread,thread_id:'body',title:'正文里匹配'}]:
                    [thread,{...thread,thread_id:'other',title:'另一个会话',updated_at:yesterday.getTime()/1000}],next_cursor:null};
            }
            if(p.id==='agent.codex.models') {
                if(releaseModels===null)await new Promise(resolve=>{releaseModels=resolve;});
                data={models:[{slug:'fixture-model',display_name:'GPT-9.2-Fixture',default_reasoning_level:'low',supported_reasoning_levels:[{effort:'low'},{effort:'persistent'}]},
                    {slug:'configured-model',display_name:'GPT-8.1-Configured',supported_reasoning_levels:[{effort:'low'},{effort:'high'}]}],model:'configured-model',effort:'low'};
            }
            if(p.id==='agent.codex.history' && holdHistory) await new Promise(resolve=>{releaseHistory=resolve;});
            if(p.id==='agent.codex.history'){
                data={owner_account:'test',thread:{...thread,thread_id:a.thread_id},next_cursor:a.cursor?null:'older',
                    turns:lag?[]:[{messages:[{role:'user',text:a.cursor?'早期内容':'提问'},{role:'assistant',text:'<script>原样显示 **回复** ![图](https://example.invalid/pixel)'}]}]};
                lag=false;
            }
            if(p.id==='agent.codex.submit') {
                if(!connected) throw Error('模拟断线');
                if(!git && !a.skip_git_repo_check)return new Response(JSON.stringify({error:'当前目录不在 Git 工作树中'}),{status:400});
                record={id:'codex_'+a.request_id,phase:'complete',codex_session_id:thread.thread_id,cwd:'/fixture',
                    result:{content:[{type:'text',text:'metadata'},{type:'text',text:'回执正文'}]}};
                data={task:{id:record.id,owner_account:'test'},record};
            }
        } else if(p?.action==='project-list') {
            data={devices:[device],local_device_id:local,projects:[{id:'demo',name:'测试工程',
                directories:[{...device,id:'main',active:true,path:'/fixture'}]}]};
        } else if(p?.action==='storage-browse') {
            data={path:'/folder',native_path:'/folder',parent:'/',entries:[],breadcrumbs:[],total:0,matched:0};
        } else if(p?.action==='node-manage') {
            calls.push(p);
            if(p.operation==='agent-workspace')data=p.params.view==='files'?{files:['src/main.rs','readme.md']}:p.params.view==='diff'?{diff:'diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n'}:git?{git:true,branch:'main',status:' M x',worktrees:['/fixture']}:{git:false};
            if(p.operation==='project-agent-sessions') data={sessions:[]};
            if(p.operation==='codex-task-list') data={jobs,total:jobs.length};
            if(p.operation==='codex-task-progress'){
                if(p.params.id==='codex_wait' && !interrupted){interrupted=true;throw Error('进度读取断线');}
                data=lost?null:record&&p.params.id===record.id?record:jobs.find(job=>job.id===p.params.id)||null;
            }
            if(!data)return new Response(JSON.stringify({error:'没有找到这个任务'}),{status:404});
        }
        return new Response(JSON.stringify(data),{status:200});
    };
    await until(()=>shown(document.getElementById('home-view')));
    const nav=key=>document.querySelector('#main-nav [data-key='+key+']').click();
    const item=title=>[...get('list').querySelectorAll('.item')].find(node=>node.querySelector('b').textContent===title);
    const submits=()=>calls.filter(c=>c.id==='agent.codex.submit');
    const reads=()=>calls.filter(c=>c.id==='agent.codex.history'||c.id==='agent.codex.sessions').length;
    nav('agents');
    await until(()=>item(thread.title),'列表');
    check(!get('list').querySelector('b b')&&get('list').textContent.includes('测试工程')&&item('另一个会话'),'标题被当成 HTML，或没有显示项目名');
    check([...get('list').querySelectorAll('.group')].map(node=>node.textContent).join()==='今天,昨天','没有按时间分组');

    // 搜索先筛选已读到的，再查各台设备的正文。
    const search=text=>{get('search').value=text;get('search').dispatchEvent(new Event('input'));};
    search('关键字');
    await until(()=>item('正文里匹配'),'正文搜索');
    check(calls.findLast(c=>c.id==='agent.codex.sessions').arguments.query==='关键字','检索没有使用原生查询');
    search('');
    await until(()=>item(thread.title)&&!item('正文里匹配'),'清空搜索');

    // 查看历史：只读，转义，不加载远端图片，翻页保持阅读位置。
    item(thread.title).click();
    await until(()=>shown(get('older')),'历史');
    check(location.hash.startsWith('#/sessions/local/codex/'),'会话没有自己的地址');
    check(get('items').textContent.includes('<script>')&&!!get('where').querySelector('[title="/fixture"]')&&!shown(get('place')),'查看历史时丢失正文，或已有会话还能改目录');
    check(get('items').querySelector('.agent-answer strong') && !get('items').querySelector('script,img'),'回复不得加载远端图片或直接解释 HTML');
    get('older').click();
    await until(()=>get('items').textContent.startsWith('早期内容'),'翻页');
    const firstMessage=get('items').firstChild, firstEntry=item(thread.title), log=get('log');
    get('items').querySelector('.agent-answer').style.minHeight='1600px';
    log.scrollTop=125;
    const readingAt=log.scrollTop, priorReads=reads();
    get('prompt').value='切页草稿';get('prompt').dispatchEvent(new Event('input'));
    nav('devices');nav('agents');
    check(get('items').firstChild===firstMessage && item(thread.title)===firstEntry && get('prompt').value==='切页草稿','切回会话页时丢失已翻页正文、列表或草稿');
    await new Promise(resolve=>setTimeout(resolve,20));
    check(readingAt>0 && log.scrollTop===readingAt,'切回长对话时阅读位置发生跳动');
    check(reads()===priorReads,'马上切回又重新读取会话和历史');
    nav('devices');
    const realNow=Date.now;
    Date.now=()=>realNow()+20000;
    holdList=true;
    nav('agents');
    await until(()=>releaseList,'后台刷新列表');
    check(item(thread.title)===firstEntry && firstMessage.isConnected && !get('prompt').disabled,'后台更新时清空列表、覆盖翻页正文或锁定输入');
    holdList=false;releaseList();
    await until(()=>!get('notice').textContent.includes('正在读取'),'列表刷新完成');
    Date.now=realNow;
    check(firstMessage.isConnected && item(thread.title)===firstEntry && get('prompt').value==='切页草稿','后台刷新破坏了编辑状态');
    check(!submits().length,'浏览历史不应发起轮次');
    check(document.documentElement.scrollWidth<=innerWidth+1,'会话页横向溢出');

    // 不只是切主导航，切到另一个会话再回来也保留翻页位置和草稿选区。
    get('prompt').setSelectionRange(1,3);
    item('另一个会话').click();
    await until(()=>location.hash.endsWith('/codex/other') && !firstMessage.isConnected && !get('send').disabled,'打开另一条历史');
    item(thread.title).click();
    await until(()=>firstMessage.isConnected,'切回已翻页会话');
    check(log.scrollTop===readingAt && get('prompt').selectionStart===1 && get('prompt').selectionEnd===3,'切会话丢失了阅读位置或选区');

    // 断线重试沿用同一个编号；换了权限或分出新会话就是另一件事。
    get('prompt').value='合成续接请求';
    const sendDisconnected=async()=>{
        const before=submits().length;
        get('send').click();
        check(!get('prompt').value&&get('items').querySelector('.said-status')?.textContent.includes('正在发送'),'等待任务编号时没有立即回显');
        await until(()=>submits().length>before && !get('send').disabled && get('questions').textContent.includes('核对结果'),'断线提交');
        check(get('prompt').value==='合成续接请求'&&!get('items').textContent.includes('合成续接请求'),'断线没有恢复草稿，或保留了一条假消息');
        return submits().at(-1).arguments;
    };
    const choose=async(name,label)=>{get(name).click();await until(()=>!get('chooser').hidden,name);[...get('chooser').querySelectorAll('.opt')].find(node=>node.textContent.startsWith(label)).click();};
    const first=await sendDisconnected();
    check(first.write===true && first.approvals_reviewer==='auto_review' && first.owner_account==='test' && first.session.action==='resume' &&
        first.session.thread_id===thread.thread_id && first.workspace===thread.workspace,'续接目标或默认权限错误');
    check((await sendDisconnected()).request_id===first.request_id,'未知结果重复派单');
    get('can').click();
    check([...get('chooser').querySelectorAll('.opt')].map(node=>node.querySelector('.grow').firstChild.textContent).join()==='只读,人工审批,自动审核'&&
        get('chooser').querySelector('[aria-checked=true]').textContent.startsWith('自动审核'),'Codex 的权限不对，或没有标出现在生效的一项');
    get('can').click();
    await choose('can','人工审批');
    check(get('can').textContent==='人工审批','选中的权限没有显示出来');
    const manual=await sendDisconnected();
    check(manual.write && manual.approvals_reviewer==='user' && manual.request_id!==first.request_id,'审批方式未绑定原收据');
    await choose('can','只读');
    get('fork').click();
    check(shown(get('options'))&&get('options').textContent.includes('分出新会话'),'分出新会话没有显示可取消的标签');
    const fork=await sendDisconnected();
    check(fork.session.action==='fork' && fork.request_id!==first.request_id && !fork.write && !fork.approvals_reviewer,'分叉误用了续接收据，或改变了只读权限');
    press(get('questions'),'核对结果');
    await until(()=>get('status').textContent.includes('没有找到这个任务'),'核对原任务');
    check(submits().length===4,'核对结果时重新提交了任务');
    await until(()=>calls.some(c=>c.id==='agent.codex.models'),'模型目录');
    check(get('who').textContent==='沿用原来的模型','已有会话被写成了新会话的默认模型');

    // 新建：目录、模型和权限。迟到的模型不影响新会话。
    connected=true;lost=false;
    get('new').click();
    await until(()=>shown(get('fresh'))&&!get('send').disabled,'新建页');
    await until(()=>get('who').textContent==='GPT-8.1 Configured低','新会话写明这台设备配置的模型和强度');
    check(!get('prompt').value && shown(get('place')) && !shown(get('questions')) && get('place').title==='/fixture','新建页残留了上一个会话的草稿或任务，或没有填好目录');
    get('who').click();
    await until(()=>get('chooser').textContent.includes('剩 76%'),'额度');
    check(get('chooser').textContent.includes('7 天')&&[...get('chooser').querySelectorAll('nav .opt')].find(node=>node.textContent.startsWith('Claude Code')).disabled,'限额没有使用原生窗口，或没有说明不可用的 Agent');
    await until(()=>get('chooser').textContent.includes('Fixture'),'模型列表');
    // 键盘：从搜索框下到模型，回车后停在强度上，再选强度就收起。
    const press1=key=>document.activeElement.dispatchEvent(new KeyboardEvent('keydown',{key,bubbles:true,cancelable:true}));
    get('chooser').querySelector('input').focus();
    press1('ArrowDown');
    check(document.activeElement.textContent==='GPT-8.1 Configured','向下没有从搜索框移到现在的模型');
    press1('ArrowUp');
    check(document.activeElement.textContent==='GPT-9.2 Fixture','不能用方向键换模型，或模型名没有写成带版本的样子');
    document.activeElement.click();
    check(document.activeElement.textContent==='低默认','选中模型后没有停在强度上，或没有标出这个模型的默认强度');
    press1('ArrowDown');
    check(document.activeElement.textContent.startsWith('持续'),'强度没有翻译，或不能用方向键选择');
    press1('ArrowUp');
    document.activeElement.click();
    check(get('chooser').hidden && get('who').textContent==='GPT-9.2 Fixture低','选中的模型和强度没有显示出来');
    get('who').click();
    get('chooser').dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true}));
    check(get('chooser').hidden && document.activeElement===get('who'),'Esc 没有收起面板，或焦点没有回到原处');

    // 换目录不丢正在写的内容。普通目录没有 Git 记录时要先确认。
    get('prompt').value='新会话草稿';
    git=false;
    get('place').click();
    press(get('chooser'),'fixture');
    press(get('chooser'),'浏览文件夹');
    const confirm=document.getElementById('picker-confirm');
    await until(()=>document.getElementById('project-picker').open && !confirm.disabled,'选择文件夹');
    confirm.click();
    await until(()=>get('place').title==='/folder','使用选中的目录');
    check(get('prompt').value==='新会话草稿','换目录丢掉了正在写的内容');
    await until(()=>shown(get('bare')),'没有 Git 记录的提醒');
    check(get('send').disabled,'没有确认就能在没有 Git 记录的目录里发送');
    get('bare-ok').click();
    check(!get('send').disabled&&!shown(get('bare')),'确认后仍不能发送');
    git=true;
    get('place').click();
    press(get('chooser'),'织域项目');
    await until(()=>[...get('chooser').querySelectorAll('[role=listbox] .opt')].length,'项目目录');
    get('chooser').querySelector('[role=listbox] .opt').click();
    check(get('place').title==='/fixture'&&get('place').textContent.includes('测试工程')&&get('prompt').value==='新会话草稿','没有绑定项目目录');

    // 项目会话：请求绑定登记的成员身份。完成后先显示答复，再换成原生记录。
    const beforeHistory=calls.filter(c=>c.id==='agent.codex.history').length;
    holdHistory=true;
    get('prompt').value='合成新会话';
    get('compose').requestSubmit();
    await until(()=>releaseHistory,'提交完成后读取历史');
    check(get('items').textContent.includes('合成新会话')&&get('items').textContent.includes('回执正文') && !get('items').textContent.includes('metadata') &&
        get('send').disabled,'历史返回前应显示答复，不能把机器回执暴露为对话或提前允许续接');
    check(!get('prompt').disabled&&!get('prompt').readOnly,'等待原生记录时不能准备下一条');
    get('prompt').value='下一轮的草稿';
    get('prompt').dispatchEvent(new Event('input'));
    get('compose').requestSubmit();
    const sent=submits().at(-1).arguments, sentCount=submits().length;
    check(!sent.workspace && sent.weviar_project?.directory_id==='main' && sent.weviar_project.incarnation==='current' &&
        sent.weviar_project.project_id==='demo' && sent.skip_git_repo_check && !sent.session,'项目请求丢失绑定');
    check(sent.model==='fixture-model' && sent.reasoning_effort==='low','没有带上选择的模型和强度');
    nav('devices');
    lag=true;holdHistory=false;releaseHistory();
    await new Promise(resolve=>setTimeout(resolve,30));
    nav('agents');
    await until(()=>get('status').textContent.includes('正在等待原生会话记录'),'空历史覆盖了原任务的回执');
    check(get('items').textContent.includes('回执正文') && get('send').disabled,'历史未落盘时提前清空回执或允许续接');
    await until(()=>get('items').textContent.includes('提问') && !get('send').disabled,'读到原生记录');
    check(get('prompt').value==='下一轮的草稿','任务结果覆盖了正在写的下一条');
    check(submits().length===sentCount,'切回后重复派单');
    check(!get('items').textContent.includes('回执正文')&&calls.filter(c=>c.id==='agent.codex.history').length>beforeHistory,'回执与原生历史重复');
    check(location.hash.endsWith('/codex/'+thread.thread_id),'完成后地址没有换成原生会话');
    await until(()=>!get('recent').hidden||true);
    get('new').click();
    await until(()=>get('recent-list').querySelector('.recent'),'最近的组合');
    check(!get('prompt').value,'上一轮的草稿流入了新会话');
    check(get('recent-list').textContent.includes('GPT-9.2 Fixture，低，自动审核')&&get('who').textContent.includes('GPT-9.2 Fixture'),'没有记住这个目录上次的选择');

    // 再打开同一个会话用缓存；重新读取才会请求。
    item(thread.title).click();
    await until(()=>get('items').textContent.includes('提问'),'再次打开');
    const count=reads();
    get('reload').click();
    await until(()=>reads()>count,'重新读取');

    // 引用文件和查看改动。
    get('add').click();
    press(get('chooser'),'引用文件@');
    await until(()=>get('chooser').textContent.includes('main.rs'),'从添加菜单查看文件');
    const picker=get('chooser').querySelector('input');
    picker.focus();
    picker.dispatchEvent(new CompositionEvent('compositionstart'));
    picker.value='中文';
    picker.dispatchEvent(new InputEvent('input',{isComposing:true}));
    picker.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true,cancelable:true}));
    check(picker.isConnected && !get('chooser').hidden,'选词时回车误选文件');
    picker.dispatchEvent(new CompositionEvent('compositionend'));
    await until(()=>get('chooser').textContent.includes('没有匹配'),'选词完成后没有更新结果');
    check(calls.some(p=>p.operation==='agent-workspace' && p.params.view==='files' &&
        p.params.query==='中文' && p.params.offset===0),'选词完成后没有从第一页查询工作区文件');
    get('chooser').querySelector('input').dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true}));
    get('prompt').value='请看 ';
    get('prompt').dispatchEvent(new KeyboardEvent('keydown',{key:'@',cancelable:true}));
    await until(()=>get('chooser').textContent.includes('main.rs'),'文件列表');
    press(get('chooser'),'main.rssrc/');
    check(get('prompt').value==='请看 @"src/main.rs" ','句中引用没有插入到光标处');
    get('work').click();
    const side=document.getElementById('side');
    await until(()=>side.textContent.includes('main')&&side.textContent.includes('+1'),'工作区改动');
    side.querySelector('.side-opt').click();
    check(side.querySelector('.diff [data-d="-"]').textContent==='-old','没有显示差异');

    // 等你确认的任务和普通会话在同一个列表里，用状态区分。
    jobs.push({id:'codex_wait',phase:'waiting_input',cwd:'/fixture',created_at:new Date().toISOString(),
        progress:{tools:[{id:'old',name:'命令',detail:'旧命令',status:'completed'},
            {id:'new',name:'命令',detail:'新的命令'+ 'x'.repeat(200),status:'inProgress'}]},
        pending:[{id:'q1',approval:true,details:{command:['npm','install'],cwd:'/fixture'},questions:[{id:'decision',options:[{label:'允许本次'},{label:'拒绝'}]}]}]});
    nodeManagement.clearTasks();
    const back=[...document.querySelectorAll('#agents-view .list-back')].find(shown);
    if(back)back.click();
    check(shown(get('list')),'窄屏不能返回会话列表');
    get('filter').click();
    press(get('filters'),'重新读取会话列表');
    get('filter').click();
    await until(()=>get('states').textContent.includes('等你确认 1'),'等你确认的件数');
    get('states').querySelector('[data-state=wait]').click();
    check(get('list').querySelectorAll('.item').length===1,'没有按状态筛选');
    get('list').querySelector('.item').click();
    await until(()=>get('status').textContent.includes('进度读取断线'),'进度查询失败后缺少提示');
    await until(()=>get('questions').textContent.includes('Codex 想运行命令'),'任务里的请求');
    check(!get('status').textContent && submits().length===sentCount,'恢复任务查询时重发或没有清除错误');
    check(get('steps').querySelector('summary').textContent.includes('新的命令') && document.documentElement.scrollWidth<=innerWidth+1,
        'Codex 最新的工具没有排在前面，或长命令挤破布局');
    check(get('questions').textContent.includes('npm install')&&location.hash.endsWith('/task/codex_wait'),'没有写明要运行的命令');
    press(get('questions'),'允许本次');
    await until(()=>calls.some(c=>c.operation==='codex-task-respond'),'提交回答');
    const answer=calls.find(c=>c.operation==='codex-task-respond').params;
    check(answer.id==='codex_wait'&&answer.request_id==='q1'&&answer.answers.decision==='允许本次','回答没有绑定原任务');
    get('states').querySelector('[data-state=""]').click();

    // 草稿按会话保存；没有 Agent 的设备说明原因，不显示别的账户的内容。
    item('另一个会话').click();
    await until(()=>get('items').textContent.includes('提问')&&!get('send').disabled,'打开另一个会话');
    get('prompt').value='线程草稿';get('prompt').dispatchEvent(new Event('input'));
    selectDevice(endpoint);
    check(!shown(document.getElementById('device-session')),'没有 Agent 的设备仍提供新建会话');
    location.hash='#/sessions/new/'+endpoint;
    await until(()=>shown(get('fresh')),'旧设备的新建页');
    check(get('prompt').placeholder.includes('还不能用')&&get('send').disabled&&!get('items').textContent,'老节点显示了其他账户的历史');
    item('另一个会话').click();
    await until(()=>get('prompt').value==='线程草稿','切换设备丢失了草稿');
}

async function exerciseAgents() {
    const get=name=>document.getElementById('agents-'+name);
    const shown=node=>Boolean(node&&node.offsetParent!==null);
    const check=(ok,msg)=>{if(!ok) throw Error(msg);};
    const until=async (fn,why='')=>{
        for(let i=0;i<150;i++){if(fn())return;await new Promise(r=>setTimeout(r,15));}
        throw Error('等待会话界面超时 '+why+' '+get('status').textContent+' '+get('notice').textContent);
    };
    const press=(root,label)=>{
        const control=[...root.querySelectorAll('button,a')].find(b=>b.textContent.trim()===label);
        check(control&&!control.disabled,'找不到可用的按钮：'+label);
        control.click();
    };
    const cc=['agent.claude-code','agent.claude-code.console','agent.claude-code.history','agent.codex.owned.v1','agent.claude.panel.v1','agent.panel.v1','project.agent.mcp.v1'];
    const id='b'.repeat(64),self='a'.repeat(64),calls=[],now=Date.now();
    const node={name:'Remote',platform:'linux',capabilities:cc};
    const panel={local:{name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'me',capabilities:[...cc,'agent.codex.history.v1']},
        csrf:'fixture',directory:[],directory_self:self,peers:[{endpoint:id,name:'Remote',ssh_user:'user',connection:'v1',last_checked:new Date().toISOString(),result:{node}}]};
    const remoteDevice={endpoint:id,device_id:id,member:'peer',incarnation:'epoch',device_name:'Remote',name:'Remote',applied:true,available:true};
    panel.mesh={domain:'test',members:[{endpoint:self,local:true,member:'self',incarnation:'local'},remoteDevice]};
    panel.storage_devices=[{id:'peer/'+id,kind:'peer',platform:'linux',connection:'v1',path:'/'},{id:'local',kind:'local',platform:'linux',path:'/'}];
    const desk={...panel.mesh.members[0],device_id:self,device_name:'Desk',available:true};
    let release,releaseSlow,holdLocal=true,failRemote=false,idle=false,question=false,pinned=false,eventStream;
    let releaseSend, toolDone=false, rejectSend=false, duplicate=0, echoed=0;
    window.EventSource=class {constructor(){this.handlers={};eventStream=this;} addEventListener(name,run){this.handlers[name]=run;} close(){}};
    const push=value=>eventStream.handlers.snapshot({data:JSON.stringify(value)});
    window.fetch=async(_,options={})=>{
        const p=options.body && JSON.parse(options.body);
        if(!p)return Response.json(panel);
        const a=p.arguments;
        calls.push(p);
        if(p.id==='agent.codex.sessions'){
            if(holdLocal)await new Promise(resolve=>{releaseSlow=resolve;});
            return Response.json({owner_account:'me',sessions:[{thread_id:'desk-thread',title:'本机 Codex 会话',workspace:'/desk',updated_at:now/1000-60}]});
        }
        if(p.action==='project-list')return Response.json({devices:[remoteDevice,desk],local_device_id:self,
            projects:[{id:'mesh-project',name:'远端工程',directories:[{...remoteDevice,id:'main',path:'/demo'},{...desk,id:'desk',path:'/desk'}]}]});
        if(p.id==='agent.codex.history')return Response.json({owner_account:'me',thread:{thread_id:a.thread_id,workspace:'/desk'},turns:[{messages:[{role:'assistant',text:'本机工程正文'}]}]});
        if(p.operation==='project-claude-open')return Response.json({id:'p',session:'bound'});
        if(p.operation==='agent-workspace')return Response.json({git:true,branch:'test-branch',status:'',diff:'',files:['src/main.rs']});
        if(p.operation==='codex-task-list')return Response.json({jobs:[],total:0});
        if(p.action==='weviar-ai'||p.action==='storage-status')return Response.json({jobs:[]});
        if(p.action!=='agent-claude')throw Error('意外请求 '+p.action+' '+p.operation);
        const remote=a.device===id;
        const reply=data=>Response.json({owner_account:remote?'user':'me',device:a.device,...data});
        if(remote&&failRemote)return new Response(JSON.stringify({error:'连接超时'}),{status:504});
        switch(p.id){
            case 'agent.claude.projects':return reply({selected:'p',projects:[{id:'p',workspace:remote?'/demo':'/desk',name:'Demo'}]});
            // s 的 CLI 没有在运行。重新启动只带回模型。
            case 'agent.claude.options':return reply({models:[{value:'default',displayName:'Default (recommended)',resolvedModel:'claude-sample-9-3',supportedEffortLevels:['low','high']},
                {value:'sample',displayName:'Sample',resolvedModel:'claude-sample-9-3',supportedEffortLevels:['low','high']},{value:'claude-sample-9-2',displayName:'Sample 9.2',resolvedModel:'claude-sample-9-2',supportedEffortLevels:['low','high']},
                {value:'lite',displayName:'Lite',resolvedModel:'claude-lite-4-5-20251001'},{value:'proxy[1m]',displayName:'Proxy (1M context)',resolvedModel:'gateway/other-vendor-7[1m]'},{value:'backup',displayName:'Backup',resolvedModel:'gateway/other-vendor-7[1m]'}],
                model:'claude-sample-9-3',effort:a.session==='s'||pinned?'high':null,effort_fixed:pinned,mode:a.session?'default':null,resuming:a.session==='s'&&!made('configure').length,commands:['compact']});
            case 'agent.claude.configure':case 'agent.claude.rename':case 'agent.claude.stop':case 'agent.claude.respond':case 'agent.claude.interrupt':return reply({ok:true});
            case 'agent.claude.fork':return reply({session_id:'copy'});
            case 'agent.claude.tool':return reply({command:'echo demo',output:toolDone?'合成执行结果':''});
            case 'agent.claude.live':
                if(idle)return reply({session_id:a.session,phase:'idle',revision:9,tools:[],tail:{source:'src',after:99,messages:[]}});
                if(a.session==='s' && duplicate){
                    const messages=duplicate===2 && echoed<2?[{role:'user',text:'相同消息',input_id:'repeat-'+(++echoed)}]:[];
                    return reply({session_id:a.session,phase:'working',revision:3,queued_ids:['repeat-1'],tail:{source:'src',after:83+echoed,messages}});
                }
                if(a.session==='s')return reply({session_id:a.session,phase:'working',revision:1,partial:a.after===40?'先查':'',tool_count:a.revision?42:0,
                    tools:a.revision?Array.from({length:30},(_,i)=>i===1?
                        {id:'command',name:'Bash',detail:'检查工程',duration:1500,status:toolDone?'completed':'running'}:
                        {id:String(i),name:'Read',status:'completed'}):[],
                    tail:{source:'src',after:a.revision?82:40,messages:a.after===40&&a.revision?[{role:'user',input_id:'queued',text:'续接'},{role:'assistant',text:'先查真机状态'}]:[]}});
                return reply({session_id:a.session,phase:'working',partial:'合成增量',queued:1,
                    pending:[question?{id:'ask',name:'AskUserQuestion',details:JSON.stringify({questions:[{question:'怎么拆？',options:[{label:'拆成三个'},{label:'不拆'}]}]})}:
                        {id:'approval',name:'Edit',details:'{"file_path":"main.rs","old_string":"旧","new_string":"新"}'}],
                    tools:Array.from({length:30},(_,i)=>({name:'Read',id:String(i)})),context:{totalTokens:42000,maxTokens:200000}});
            case 'agent.claude.limits':return reply({usage:{five_hour:{utilization:35}}});
            case 'agent.claude.sessions':return reply({sessions:remote?[{session_id:'s',title:'远端会话',last_modified:now-3600000},
                {session_id:'wait',title:'等回答的会话',last_modified:now-7200000,phase:'waiting_input',route_id:'r'}]:[{session_id:'slow',title:'本机 Claude 会话',last_modified:now-1800000}]});
            case 'agent.claude.messages':
                if(!remote)await new Promise(r=>release=r);
                return reply({messages:[{role:'assistant',text:!remote?'迟到的本机回复':a.before?'第一段':'第二段'}],before:a.before?0:14,source:'src',after:a.before?14:40});
            case 'agent.claude.create':return reply({session_id:'new'});
            case 'agent.claude.resume':return reply({session_id:a.session});
            case 'agent.claude.send':
                if(a.text==='续接')await new Promise(resolve=>releaseSend=resolve);
                if(rejectSend)throw Error('模拟回执中断');
                if(a.text==='相同消息')return reply({id:'repeat-'+(++duplicate),session_id:a.session});
                return reply({id:'queued',session_id:a.session});
            default:throw Error('意外能力 '+p.id);
        }
    };
    await until(()=>shown(document.getElementById('home-view')));
    const nav=key=>document.querySelector('#main-nav [data-key='+key+']').click();
    const item=title=>[...get('list').querySelectorAll('.item')].find(row=>row.querySelector('b').textContent===title);
    const made=op=>calls.filter(c=>c.id==='agent.claude.'+op);

    // 一台设备读得慢，不拖住其他设备的会话。
    nav('agents');
    await until(()=>item('远端会话')&&releaseSlow,'先回来的先显示');
    check(!item('本机 Codex 会话')&&get('notice').textContent.includes('Desk 的 Codex'),'慢的设备阻塞了列表，或没有说明还在读哪一台');
    holdLocal=false;releaseSlow();
    await until(()=>item('本机 Codex 会话'),'后回来的补进列表');
    check([...get('list').querySelectorAll('.item b')].map(b=>b.textContent).join()==='本机 Codex 会话,本机 Claude 会话,远端会话,等回答的会话','各设备的会话没有按时间合并');
    check(item('远端会话').textContent.includes('远端工程')&&item('等回答的会话').textContent.includes('等你确认'),'会话缺少项目名或状态');

    // 迟到的历史不会串到别的设备；翻页沿用原日志标识；查看不启动模型。
    item('本机 Claude 会话').click();
    await until(()=>release,'本机历史挂起');
    item('远端会话').click();
    await until(()=>get('items').textContent.includes('第二段'),'远端历史');
    release();
    get('older').click();
    await until(()=>get('items').textContent.includes('第一段'),'更早的内容');
    check(!get('items').textContent.includes('迟到') && made('messages').at(-1).arguments.source==='src','跨设备串页或分页缺少原日志标识');
    check(get('where').textContent.includes('Remote')&&get('mark').textContent==='Claude Code'&&!!get('where').querySelector('[title="/demo"]'),'标题没有写明设备、Agent 和目录');

    // 模型写具体版本：别名从实际的模型 ID 取版本，旧版本收起，正在用的那个打勾。
    const rows=()=>[...get('chooser').querySelectorAll('[data-col=main] .opt')].map(row=>row.textContent), row=(col,text)=>[...get('chooser').querySelectorAll('[data-col='+col+'] .opt')].find(node=>node.textContent.startsWith(text));
    await until(()=>get('who').textContent==='Sample 9.3高','正在用的模型和强度');
    get('who').click();
    check(rows().join()==='Sample 9.3默认,Lite 4.5,other-vendor-7 1M对应 Proxy、Backup,旧版本1'&&row('main','Sample 9.3').getAttribute('aria-checked')==='true','模型没有写具体版本，或没有标出现在用的');
    row('main','旧版本').click();
    check(rows().at(-1)==='Sample 9.2'&&row('levels','高').getAttribute('aria-checked')==='true','旧版本没有展开，或没有标出现在的强度');
    row('main','Lite 4.5').click();
    check(get('chooser').hidden&&get('who').textContent==='Lite 4.5'&&get('can').textContent==='手动确认','不分强度的模型仍在问强度，或没有显示现在的权限');
    check(!calls.some(c=>/\.(resume|send|create)$/.test(c.id||'')),'查看历史启动了模型');

    const send=async(text,session,how='send')=>{
        get('prompt').value=text;
        await until(()=>!get('send').disabled,'可以发送');
        get(how).focus();
        get(how).click();
        await until(()=>made('send').some(c=>c.arguments.session===session&&c.arguments.text===text),'发送 '+text);
        const request=made('send').find(c=>c.arguments.session===session&&c.arguments.text===text).arguments;
        check(request.connection==='v1' && request.owner_account==='user' && request.id==='p','发送未绑定原账户');
        await until(()=>!get('send').disabled,'发送完成');
        return request;
    };
    const beforeProjects=made('projects').length;
    const sending=send('续接','s');
    await until(()=>releaseSend,'等待远端回执');
    check(!get('prompt').value && get('items').textContent.includes('续接正在发送') && get('send').disabled,'慢连接没有本地回显');
    check(document.activeElement===get('prompt')&&!get('prompt').readOnly,'鼠标发送后不能继续输入');
    get('prompt').value='等回执时写的内容';
    get('prompt').dispatchEvent(new Event('input'));
    get('compose').requestSubmit();
    check(made('send').length===1,'等待回执时重复提交');
    releaseSend();
    await sending;
    check(get('prompt').value==='等回执时写的内容','发送成功覆盖新草稿');
    get('prompt').value='';get('prompt').dispatchEvent(new Event('input'));
    check(made('projects').length===beforeProjects,'续接后又读取了所有项目');
    check(made('resume').length===1,'织域以外启动的会话没有先接回');
    const adopted=made('configure').at(-1).arguments;
    check(adopted.model==='lite'&&adopted.effort===null&&adopted.mode==='default','换到不分强度的模型时没有把原来的强度去掉，或没有写明页面上显示的权限');
    await until(()=>get('partial').textContent.includes('先查'),'流式文字');
    const beforePause=made('live').length;
    nav('devices');
    await new Promise(resolve=>setTimeout(resolve,300));
    check(made('live').length===beforePause,'离开会话页后仍在轮询');
    nav('agents');
    await until(()=>get('items').textContent.includes('先查真机状态')&&!get('partial').textContent,'接着读');
    check(get('steps').textContent.includes('共 42 步') && get('steps').textContent.includes('最近 30 步'),'显示上限被当作总数');
    check(get('items').textContent.split('续接').length===2 && get('items').textContent.includes('第一段'),'丢失正文、重复回显或覆盖了翻页历史');
    const steps=get('steps').querySelector('details');
    check(steps.firstChild.textContent.includes('进行中运行命令 · 检查工程')&&steps.textContent.includes('1.5 秒'),'把已结束的首项当成在运行，或把毫秒当成秒');
    steps.open=true;
    const command=steps.querySelectorAll('li details')[1];
    command.open=true;
    await until(()=>command.textContent.includes('echo demo'),'按需展开命令');
    toolDone=true;
    await until(()=>command.textContent.includes('合成执行结果'),'完成后刷新工具输出');
    check(command.isConnected&&command.open&&steps.open&&!steps.firstChild.textContent.includes('进行中'),'工具状态刷新丢失了展开位置或仍在显示进行中');
    steps.open=false;
    check(shown(get('stop'))&&!shown(get('send'))&&!shown(get('steer')),'正在做事又没写内容时，发送的位置没有换成停止');
    get('prompt').value='插一句';get('prompt').dispatchEvent(new Event('input'));
    check(shown(get('steer'))&&shown(get('send'))&&get('send').textContent==='排队发送','进行中没有区分排队和立即引导');
    check((await send('插一句','s','steer')).message_mode==='steer'&&made('configure').length===1,'立即引导没有使用对应的方式，或没有改动也重新提交了设置');
    get('prompt').dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowUp',ctrlKey:true,cancelable:true}));
    check(get('prompt').value==='插一句','取回原文时混入了发送状态');
    get('prompt').dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowDown',ctrlKey:true,cancelable:true}));
    await send('相同消息','s');
    await send('相同消息','s');
    await until(()=>echoed===2,'接收两条同文消息');
    check(get('items').textContent.split('相同消息').length===3 && get('items').textContent.includes('引导已提交'),'被更早的待确认项挡住，或把同文消息合成了一条');
    rejectSend=true;
    get('prompt').value='保留这条草稿';
    get('send').click();
    get('prompt').value='接着写的内容';get('prompt').dispatchEvent(new Event('input'));
    await until(()=>get('status').textContent.includes('待核对')&&!get('send').disabled,'发送回执丢失');
    check(get('prompt').value==='接着写的内容','失败后覆盖了正在输入的新草稿');
    item('本机 Codex 会话').click();
    await until(()=>get('items').textContent.includes('本机工程正文'),'切换到另一台设备的会话');
    check(!get('prompt').value && !get('options').textContent.includes('取回上一条'),'待核对内容串到另一个会话');
    item('远端会话').click();
    await until(()=>get('status').textContent.includes('待核对')&&!get('send').disabled,'切回待核对的会话');
    check(get('prompt').value==='接着写的内容','切换丢失了下一条草稿');
    press(get('options'),'取回上一条');
    check(get('prompt').value==='保留这条草稿','没有恢复待核对的原文');
    press(get('options'),'切回下一条草稿');
    check(get('prompt').value==='接着写的内容','两份草稿被混在一起');
    press(get('options'),'取回上一条');
    const readsAfterFailure=made('live').length;
    await until(()=>made('live').length>readsAfterFailure,'失败后原来的任务继续跟随');
    check(get('prompt').value==='保留这条草稿'&&!get('items').textContent.includes('保留这条草稿')&&get('status').textContent.includes('待核对'),'刷新把回执异常清掉了');
    rejectSend=false;
    get('stop').click();
    await until(()=>made('interrupt').some(c=>c.arguments.session==='s'),'停止');

    // 新建：换设备会换成那台设备可用的 Agent；设置在发送前送达同一个会话。
    get('new').click();
    get('place').click();
    press(get('chooser'),'Remote');
    await until(()=>[...get('chooser').querySelectorAll('[role=listbox] .opt')].some(row=>row.title!==undefined&&row.textContent.includes('/demo')),'远端目录');
    [...get('chooser').querySelectorAll('[role=listbox] .opt')].find(row=>row.textContent.includes('/demo')).click();
    check(get('who').title.startsWith('Claude Code')&&get('place').title==='/demo','没有切换到目标设备可用的 Agent');
    get('who').click();
    await until(()=>row('main','Sample 9.3')&&get('chooser').textContent.includes('5 小时剩 65%'),'模型和额度');
    check([...get('chooser').querySelectorAll('nav .opt')].find(row=>row.textContent.startsWith('Codex')).disabled,'仅支持 Claude Code 的设备提供了 Codex');
    row('main','旧版本').click();row('main','Sample 9.2').click();row('levels','低').click();
    get('can').click();
    get('chooser').dispatchEvent(new KeyboardEvent('keydown',{key:'3',bubbles:true}));
    check(get('chooser').hidden&&get('can').textContent==='计划模式','数字键没有选中对应的权限');
    await send('新建','new');
    const settings=made('configure').at(-1).arguments;
    check(made('create').length===1&&settings.session==='new'&&settings.device===id&&settings.effort==='low'&&settings.model==='claude-sample-9-2'&&settings.mode==='plan','设置未送达新会话');
    check(location.hash.endsWith('/claude/new'),'新会话没有自己的地址');

    // 项目会话绑定登记的成员身份。
    get('new').click();
    get('place').click();
    press(get('chooser'),'织域项目');
    await until(()=>[...get('chooser').querySelectorAll('[role=listbox] .opt')].some(row=>row.textContent.includes('/demo')),'项目目录');
    [...get('chooser').querySelectorAll('[role=listbox] .opt')].find(row=>row.textContent.includes('/demo')).click();
    await send('项目会话','bound');
    const launch=calls.find(c=>c.operation==='project-claude-open');
    check(launch?.endpoint===id && launch.connection==='v1' && launch.params.project.member==='peer' && launch.params.project.project_id==='mesh-project','项目会话未绑定远端项目');

    // 审批写清改什么；提问可以选；分出新会话不动原会话。
    await until(()=>get('questions').textContent.includes('Claude Code 想修改文件'),'审批');
    check(get('questions').textContent.includes('main.rs')&&get('questions').querySelector('.diff [data-d="+"]').textContent==='+新'&&get('options').textContent.includes('已排队 1 条'),'审批没有写明文件和改动，或没有显示排队数');
    check(get('steps').textContent.includes('至少 30 步'),'旧设备的滚动窗口被标成精确总数');
    question=true;
    press(get('questions'),'允许本次');
    await until(()=>made('respond').some(c=>c.arguments.request_id==='approval'&&c.arguments.response.behavior==='allow'),'允许');
    await until(()=>get('questions').textContent.includes('怎么拆？'),'提问');
    press(get('questions'),'回答');
    await until(()=>get('questions').textContent.includes('还有问题没有回答'),'漏答提醒');
    press(get('questions'),'拆成三个');
    press(get('questions'),'回答');
    await until(()=>made('respond').some(c=>c.arguments.request_id==='ask'),'回答');
    check(made('respond').at(-1).arguments.response.updatedInput.answers['怎么拆？']==='拆成三个','回答没有对应到问题');
    get('work').click();
    press(document.getElementById('side'),'用量');
    await until(()=>document.getElementById('side').textContent.includes('已用约 42k'),'上下文用量');
    get('fork').click();
    await send('分出去做','copy');
    check(made('fork').at(-1).arguments.session==='bound'&&location.hash.endsWith('/claude/copy'),'分出新会话没有基于原会话，或没有切换过去');
    check(made('configure').at(-1).arguments.session==='copy'&&made('configure').at(-1).arguments.mode==='plan'&&get('can').textContent==='计划模式'&&get('who').textContent.startsWith('Sample 9.'),'分出的会话没有沿用页面上显示的权限，或没有写出模型');
    get('rename').click();
    const ask=document.getElementById('ask-dialog');
    await until(()=>ask.open,'重命名');
    document.getElementById('ask-value').value='新名字';
    document.getElementById('ask-accept').click();
    await until(()=>made('rename').some(c=>c.arguments.title==='新名字'&&c.arguments.session==='copy')&&get('subject').textContent==='新名字','改名');

    // 会话结束后退出高频轮询，仍要低频补读其他入口的消息。
    idle=true;
    await until(()=>!get('phase').textContent,'回到空闲');
    const quiet=made('live').length;
    await new Promise(resolve=>setTimeout(resolve,200));
    check(made('live').length===quiet&&!shown(get('stop')),'空闲后仍在高频轮询');

    // 一台设备读不到时保留它上次的会话，并写明是哪一台。
    failRemote=true;
    get('filter').click();press(get('filters'),'重新读取会话列表');get('filter').click();
    await until(()=>get('notice').textContent.includes('没有读到 Remote'),'读取失败说明');
    check(item('远端会话')&&item('本机 Codex 会话')&&get('notice').textContent.includes('上次的结果'),'读取失败时丢掉了上次的会话');

    // 设备换了连接：正在看的会话用新连接重新打开，没发出的内容还在。
    failRemote=false;
    item('远端会话').click();
    await until(()=>get('items').textContent.includes('第二段'),'重新打开');
    get('prompt').value='没发出的内容';get('prompt').dispatchEvent(new Event('input'));
    panel.peers=[{...panel.peers[0],connection:'v2'}];
    panel.storage_devices=[{...panel.storage_devices[0],connection:'v2'},panel.storage_devices[1]];
    const before=calls.length;
    push(panel);
    await until(()=>calls.slice(before).some(c=>c.id==='agent.claude.messages'&&c.arguments.connection==='v2'),'用新连接重读');
    check(get('prompt').value==='没发出的内容'&&location.hash.endsWith('/claude/s'),'换连接时丢了草稿或会话');
    check(!calls.slice(before).some(c=>c.arguments?.device===id&&c.arguments.connection!=='v2'),'仍在使用旧连接');

    // 设备用环境变量固定了强度：只列这一档并写明原因，不给选了也不起作用的选项。
    pinned=true;
    get('who').click();
    get('chooser').querySelector('[aria-label="重新读取模型列表"]').click();
    await until(()=>get('chooser').textContent.includes('CLAUDE_CODE_EFFORT_LEVEL'),'固定的强度');
    check([...get('chooser').querySelectorAll('[data-col=levels] .opt')].map(node=>node.textContent).join()==='高','仍列出了改不动的强度');
    check(document.documentElement.scrollWidth<=innerWidth+1,'会话页横向溢出');
}
// A native log may advance without a state notification, even after the worker
// reported idle. Only the selected, visible conversation should follow it.
async function exerciseSessionRefresh() {
    const get=name=>document.getElementById('agents-'+name);
    const check=(ok,why)=>{if(!ok)throw Error(why);};
    const until=async (fn,why)=>{
        for(let i=0;i<220;i++){if(fn())return;await new Promise(r=>setTimeout(r,20));}
        throw Error(why+' '+get('status').textContent+' '+get('items').textContent.slice(-120));
    };
    const nav=key=>document.querySelector('#main-nav [data-key='+key+']').click();
    const item=title=>[...get('list').querySelectorAll('.item')].find(row=>row.querySelector('b').textContent===title);
    const panel={local:{name:'Desk',platform:'linux',version:'1',running:true,ssh_account:'me',
        capabilities:['agent.claude-code.console','agent.claude.panel.v1','agent.codex.history.v1','agent.codex.delegate','terminal.background.v1']},
        csrf:'fixture',peers:[],directory:[],storage_devices:[]};
    const thread={thread_id:'thread',title:'外部 Codex',workspace:'/work',updated_at:Date.now()/1000};
    let reads=0, native=0, fail=false, hold=false, late, pending=false, stream=0;
    const prefix='# 固定开头\n\n[安全链接](https://example.com) ![图](https://example.com/image)\n\n```js\nconsole.log(1)\n```\n\n'+
        '用于翻看的文字。\n\n'.repeat(60);
    const writes=[], cursors=[];
    window.EventSource=class {addEventListener(){} close(){}};
    window.fetch=async(_,options={})=>{
        if(!options.body)return Response.json(panel);
        const p=JSON.parse(options.body), a=p.arguments;
        const reply=data=>Response.json({owner_account:'me',...data});
        if(p.action==='project-list')return reply({devices:[],projects:[]});
        if(p.action==='storage-status'||p.action==='weviar-ai'||p.operation==='codex-task-list')return reply({jobs:[]});
        switch(p.id){
            case 'agent.claude.projects':return reply({projects:[{id:'p',workspace:'/demo'}]});
            case 'agent.claude.sessions':return reply({sessions:[{session_id:'s',title:'协作台会话',phase:'idle',route_id:'r',last_modified:Date.now()}]});
            case 'agent.claude.options':return reply({models:[]});
            case 'agent.claude.messages':
                // The latest page is full of tools, stripped out by the panel.
                if(!a.before)return reply({messages:[],before:8,after:10,source:'src'});
                return reply({messages:[{role:'assistant',text:a.before===5?'较早记录':'等检查结束'}],
                    before:a.before===5?0:5,source:'src',after:a.before});
            case 'agent.claude.live':{
                cursors.push(a.after);
                if(fail)throw Error('模拟读取中断');
                if(hold)await new Promise(resolve=>{late=resolve;});
                reads++;
                const after=reads===1?10:reads===2?15:20;
                const text=after===15?'检查通过':after===20?'任务已完成':'';
                return reply({session_id:'s',phase:stream?'working':pending?'waiting_input':'idle',revision:1,tools:[],
                    partial:stream?prefix+'逐步输出'.repeat(stream):'',
                    pending:pending?[{id:'req',name:'Read',details:'{}'}]:[],
                    tail:{source:'src',after,more:after===15,messages:after>a.after?[{role:'assistant',text}]:[]}});
            }
            case 'agent.codex.sessions':return reply({sessions:[thread]});
            case 'agent.codex.history':{
                if(!a.cursor)native++;
                const done=native>=3;
                return reply({thread:{...thread,status:done?'idle':'active'},next_cursor:a.cursor?null:'older',
                    turns:[{id:a.cursor?'one':'two',status:done?'completed':'inProgress',
                        messages:[{role:'assistant',text:a.cursor?'上轮结果':done?'最终答复':'还在处理'}]}]});
            }
            default:writes.push(p.id||p.action);throw Error('意外调用 '+p.id);
        }
    };
    await until(()=>document.getElementById('home-view')?.offsetParent,'首页');
    nav('agents');
    await until(()=>item('协作台会话')&&item('外部 Codex'),'会话列表');
    item('协作台会话').click();
    await until(()=>reads===1 && get('items').textContent.includes('等检查结束'),'最新一页只有工具时漏掉正文');
    await new Promise(resolve=>setTimeout(resolve,120));
    get('older').click();
    await until(()=>get('items').textContent.includes('较早记录'),'翻页');
    const older=get('items').firstChild;
    older.style.minHeight='1500px';
    get('log').scrollTop=100;
    get('prompt').value='保留草稿';
    get('prompt').dispatchEvent(new Event('input'));
    await until(()=>get('items').textContent.includes('任务已完成'),'空闲后漏掉延迟落盘的最终回复');
    check(cursors.slice(0,3).join()==='10,10,15'&&older.isConnected&&get('log').scrollTop===100&&
        get('prompt').value==='保留草稿'&&!get('stop').offsetParent,'刷新破坏游标、阅读位置、草稿或运行状态');
    check(!get('latest').hidden&&get('latest').textContent.includes('新消息'),'上翻时没有新消息提醒');
    get('latest').click();
    check(get('latest').hidden,'跳转到底部没有清除提醒');
    nav('devices');
    const paused=reads;
    await new Promise(resolve=>setTimeout(resolve,900));
    check(reads===paused,'离开后继续请求');
    pending=true;
    nav('agents');
    await until(()=>get('questions').textContent.includes('Claude Code 想'),'切回后没有发现外部审批');
    pending=false;
    get('reload').click();
    await until(()=>!get('questions').textContent,'重新读取只更新了历史');
    check(older.isConnected&&get('prompt').value==='保留草稿','手动核对状态时丢失翻页内容或草稿');
    fail=true;
    document.dispatchEvent(new Event('visibilitychange'));
    window.dispatchEvent(new Event('online'));
    await until(()=>get('status').textContent.includes('重试'),'丢失同步没有提示');
    fail=false;
    await until(()=>!get('status').textContent,'网络恢复后没有继续读取');
    stream=1;
    window.dispatchEvent(new Event('online'));
    await until(()=>get('partial').querySelector('h1'),'开始流式输出');
    const heading=get('partial').querySelector('h1'), log=get('log');
    check(!get('partial').querySelector('img') && get('partial').querySelector('.agent-copy') &&
          get('partial').querySelector('a').rel.includes('noopener'),'流式回复的图片、链接和代码处理不一致');
    getSelection().selectAllChildren(heading);
    log.scrollTop=log.scrollHeight-log.clientHeight-60;
    const reading=log.scrollTop;
    stream=2;
    await until(()=>get('partial').textContent.includes('逐步输出逐步输出'),'更新末段');
    check(heading.isConnected&&getSelection().toString()==='固定开头','流式刷新清掉了已经选中的段落');
    check(log.scrollTop===reading,'刚上翻一点又被拉到底部');
    getSelection().removeAllRanges();
    stream=0;
    hold=true;
    window.dispatchEvent(new Event('online'));
    await until(()=>late,'等待迟到请求');
    const inFlight=cursors.length;
    document.dispatchEvent(new Event('visibilitychange'));
    window.dispatchEvent(new Event('online'));
    await new Promise(resolve=>setTimeout(resolve,60));
    check(cursors.length===inFlight,'同时恢复可见和联网产生了并发读取');
    item('外部 Codex').click();
    late();
    await until(()=>get('items').textContent.includes('还在处理'),'Codex 开始跟随');
    get('older').click();
    await until(()=>get('items').textContent.includes('上轮结果'),'Codex 翻页');
    const first=get('items').firstChild;
    await until(()=>get('items').textContent.includes('最终答复'),'连续两次相同内容后漏了完成状态');
    check(first.isConnected&&[...get('items').querySelectorAll('.agent-answer')].map(n=>n.textContent.trim()).join()==='上轮结果,最终答复'&&!get('prompt').disabled,'旧记录串页、翻页丢失或输入未恢复');
    check(!writes.length,'只读跟随触发写入 '+writes.join());
}
test('会话同步在空闲后补齐正文，断线、翻页和外部任务结束后继续跟随',t=>browserCheck(t,'nodes.html',exerciseSessionRefresh));
test('会话列表合并各台设备，Claude Code 的查看、发送、审批和分出都绑定原会话',t=>browserCheck(t,'nodes.html',exerciseAgents));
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
        const control = [...parent.querySelectorAll('button,a')].find(b=>b.textContent.trim()===label);
        if (!control || control.disabled) throw Error('不能点击 '+label);
        control.click();
    };
    const check = (condition,message) => { if (!condition) throw Error(message); };
    const until = async (condition,message) => {
        for (let i=0;i<100;i++) { if (condition()) return; await new Promise(r=>setTimeout(r,10)); }
        throw Error(message);
    };
    const a = 'a'.repeat(64), b = 'b'.repeat(64);
    const agents=['terminal.sessions','agent.claude-code.console','project.agent.mcp.v1'];
    const members = [a,b].map((endpoint,i)=>({endpoint,member:'member'+i,incarnation:'generation'+i,local:!i,name:i?'Windows 节点':'工作站'}));
    const devices = members.map(m=>({...m,device_id:m.endpoint,device_name:m.name,available:true}));
    const sources = [{id:'local',kind:'local',platform:'linux',path:'/work'},
        {id:'peer/'+b,kind:'peer',platform:'windows',path:'/',connection:'connection-b'}];
    const panel = {directory_self:a,csrf:'fixture',mesh:{domain:'fixture-domain',members,projects_revision:0},directory:[],
        local:{name:'工作站',platform:'linux',running:true,capabilities:agents},storage_devices:sources,
        peers:[{endpoint:b,connection:'connection-b',last_checked:new Date().toISOString(),
            result:{node:{name:'Windows 节点',capabilities:agents},resources:{sampled_at:1}}}]};
    const calls = [], projects = [];
    let deferPath, delayedPath, lostCreation=true;
    let holdCatalog=false, releaseCatalog, staleCatalog=null, releaseStale;
    const heldReads = new Map();
    let holdSessions, releaseSessions;
    window.fetch = async (_,options={})=>{
        const p=options.body && JSON.parse(options.body);
        let value=panel;
        if (p) {
            calls.push(p);
            if (p.action==='project-list') {
                if (holdCatalog) await new Promise(resolve=>{releaseCatalog=resolve;});
                const stale=staleCatalog;
                staleCatalog=null;
                value={projects:stale?await stale:projects,devices,local_device_id:a};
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
                value={sessions:p.endpoint===b?[{id:'linked-session',label:'原生会话',path:'W:\\',main_directory:'d1',native_project_id:'native',phase:'waiting_input'},
                    {id:'moved',label:'旧路径里的会话',path:'W:\\old',main_directory:'d1'}]:[]};
            }
            else if (p.action==='terminal-new') value={session:{id:'1234567890abcdef'}};
            else if (p.action==='terminal-attach') value={launched:false,ssh_command:'fixture'};
            else value={};
        }
        return new Response(JSON.stringify(value));
    };
    await new Promise(r=>document.addEventListener('DOMContentLoaded',r,{once:true}));
    await until(()=>!id('home-view').hidden,'未初始化节点');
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
    check(id('ask-dialog').open,'没有显示新文件夹名称输入框');
    id('ask-value').value='new-folder';
    id('ask-accept').click();
    await until(()=>id('picker-path').value==='/work/new-folder' && !id('picker-confirm').disabled,'未选中新建目录');
    check(!projects.length,'尚未确认就登记了目录');
    id('picker-confirm').click();
    await until(()=>id('picker-error').textContent.includes('模拟返回丢失'),'创建结果不确定时丢失原选择');
    id('picker-confirm').click();
    await until(()=>!id('project-picker').open && id('project-title').textContent==='测试项目','创建项目失败');
    const rows=()=>[...id('project-directories').querySelectorAll('.project-dir')];
    check([...rows()[0].querySelectorAll('button')].find(b=>b.textContent==='移除目录').disabled,
        '允许直接移除项目的最后一个目录');
    check(location.hash==='#/projects/p'&&id('project-list').querySelector('.item').textContent.includes('1 台设备，1 个目录'),'项目没有自己的地址，或列表缺少摘要');
    const filter = id('project-filter');
    filter.value='无匹配';filter.dispatchEvent(new Event('input'));
    check(!id('project-list').querySelector('.item') && id('project-title').textContent==='测试项目','筛选改变了当前项目');
    filter.value='';filter.dispatchEvent(new Event('input'));
    id('project-add').click();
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
    await until(()=>!id('project-picker').open && rows().length===2,'目录没有加进项目');
    check(projects[0].directories[1].path==='W:\\','SFTP 路径未转为设备原生路径');
    click(rows()[1],'移除目录');
    check(id('confirm-dialog').open && id('confirm-description').textContent.includes('W:\\'),'目录移除没有确认目标路径');
    id('confirm-dialog').close('cancel');
    await new Promise(r=>setTimeout(r,0));
    check(!calls.some(p=>p.action==='project-directory-remove'),'取消后仍移除了目录');
    deferPath='W:\\'; delayedPath=null;
    click(rows()[1],'浏览文件');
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
    click(rows()[1],'打开终端');
    await until(()=>calls.some(p=>p.action==='terminal-attach'),'未连接到新终端');
    check(calls.some(p=>p.action==='terminal-new' && p.cwd==='W:\\' && p.endpoint===b && p.connection==='connection-b'),
        '终端丢失工作目录或选错设备');

    // 项目里的会话：按登记的目录归类，打开时带着登记的成员身份。
    click(tabs,'项目');
    const sessions=id('project-sessions');
    await until(()=>sessions.textContent.includes('原生会话'),'没有列出项目里的会话');
    check(!sessions.textContent.includes('旧路径里的会话')&&sessions.textContent.includes('等你确认')&&sessions.textContent.includes('Windows 节点'),'旧路径里的会话仍算在项目里，或没有写明设备和状态');
    const asked=calls.filter(p=>p.operation==='project-agent-sessions');
    check(new Set(asked.map(p=>p.endpoint)).size===2&&asked.every(p=>p.params.project_id==='p')&&asked.filter(p=>p.endpoint===b).every(p=>p.connection==='connection-b'),'项目会话没有按设备读取，或没有绑定设备连接');
    click(rows()[1],'在这里新建会话');
    check(location.hash.startsWith('#/sessions/new/'+b)&&id('agents-place').title==='W:\\'&&id('agents-place').textContent.includes('测试项目'),'新建会话没有带上项目、设备和目录');
    click(tabs,'项目');
    sessions.querySelector('a').click();
    check(id('agents-subject').textContent==='原生会话'&&location.hash==='#/sessions/'+b+'/claude/linked-session'&&id('agents-where').textContent.includes('测试项目'),'没有打开选中的项目会话');
    click(tabs,'项目');
    // 自动读取还没回来时点「重新读取」也要生效，迟到的旧目录不能盖掉新的。
    const oldCatalog=structuredClone(projects), beforeStale=calls.filter(p=>p.action==='project-list').length;
    await until(()=>!id('project-refresh').disabled,'重新读取一直不可用');
    staleCatalog=new Promise(resolve=>{releaseStale=()=>resolve(oldCatalog);});
    panel.mesh.projects_revision=(panel.mesh.projects_revision||0)+1;
    await load();
    await until(()=>calls.filter(p=>p.action==='project-list').length>beforeStale,'项目版本变化后没有自动读取');
    projects[0].directories[1].path='W:\\moved';
    id('project-refresh').click();
    await until(()=>rows()[1].textContent.includes('W:\\moved')&&!sessions.querySelector('a'),'目录换了路径后仍列出旧路径里的会话');
    releaseStale();
    await new Promise(resolve=>setTimeout(resolve,20));
    check(rows()[1].textContent.includes('W:\\moved'),'迟到的自动读取盖掉了手动读取的结果');
    devices[1]={...devices[1],incarnation:'replacement'};
    panel.mesh.members[1]={...members[1],incarnation:'replacement'};
    projects[0].directories[1].active=false;
    id('project-refresh').click();
    await until(()=>rows()[1].textContent.includes('原来的成员已离开'),'身份接替未保留原登记');
    check([...rows()[1].querySelectorAll('button')].filter(c=>['浏览文件','打开终端','在这里新建会话'].includes(c.textContent)).every(c=>c.disabled),
        '旧目录错误指向替代设备');
    projects.push({id:'another',name:'另一个项目',directories:[{...projects[0].directories[0],id:'another-dir',path:'/another'}]});
    id('project-refresh').click();
    const projectLink=name=>[...id('project-list').querySelectorAll('a')].find(control=>control.title===name);
    await until(()=>projectLink('另一个项目'),'缺少并存的另一个项目');

    // 切换项目后，前一个项目迟到的会话不能写进新项目。
    holdSessions='p';
    id('project-refresh').click();
    await until(()=>releaseSessions,'没有发起原项目的会话请求');
    projectLink('另一个项目').click();
    await until(()=>id('project-title').textContent==='另一个项目'&&!id('project-sessions-note').textContent.includes('正在读取'),'没有切换项目');
    holdSessions=null;releaseSessions();await new Promise(r=>setTimeout(r,0));
    check(id('project-title').textContent==='另一个项目'&&!sessions.textContent.includes('原生会话')&&rows()[0].textContent.includes('/another'),'旧项目请求覆盖了新项目的内容');
    history.back();
    await until(()=>id('project-title').textContent==='测试项目','后退没有回到上一个项目');
    projects.splice(0,projects.length,{id:'second',name:'同一时间新增的项目',needs_directory:true,directories:[]});
    id('project-refresh').click();
    await until(()=>id('project-title').textContent==='同一时间新增的项目','已删除的项目仍在显示');
    check(id('project-summary').textContent.includes('目录已经全部移除') && id('project-session').disabled &&
        !id('project-detail').hidden && !id('project-add').disabled && !id('project-remove').disabled, '空项目应允许补目录或删除，并暂停新建会话');
}
test('项目页登记真实目录，会话按登记的设备和目录打开', t=>browserCheck(t,'nodes.html',exerciseProjects));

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
        {label:'查看进程',hint:'b'.repeat(64),run(){}}
    ]);
    // 首页只有搜索按钮，点开后中控栏接管键盘。
    id('btn-open-cmd').click();
    const list = id('command-list'), input = id('command-query');
    check(innerWidth === 360 && document.activeElement === input && !list.hidden, '命令回归未在 360px 中打开');
    check(list.scrollWidth <= list.clientWidth + 1 && document.documentElement.scrollWidth <= innerWidth,
        '长设备标识或提示撑出了命令面板');
    for (const row of list.children) check(row.scrollWidth <= row.clientWidth + 1, '命令条目内容横向溢出');
    input.value = 'a'.repeat(16);
    input.dispatchEvent(new Event('input'));
    input.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter',bubbles:true}));
    check(executed && list.hidden, '折行后无法筛选并执行命令');

    // 单行输入框：取消和空内容都返回 null，不能和上一次的结果混在一起。
    const cancelled = WeviarUI.ask({title:'改名', label:'名称', value:'旧名称'});
    id('ask-dialog').querySelector('[value=cancel]').click();
    check(await cancelled === null, '取消输入仍返回了内容');
    const named = WeviarUI.ask({title:'改名', label:'名称', value:'旧名称'});
    check(id('ask-value').value === '旧名称', '输入框没有带上原来的内容');
    id('ask-value').value = ' 新名称 ';
    id('ask-accept').click();
    check(await named === '新名称', '没有返回输入的内容');

    // 时间和容量的写法全站共用。
    const at = new Date(2026, 11, 23, 14, 32).getTime();
    check(WeviarUI.when(at - 30000, at) === '刚刚' && WeviarUI.when(at - 86400000, at) === '昨天 14:32'
        && WeviarUI.updated(at - 180000, at) === '更新于 3 分钟前', '时间写法不一致');
    check(WeviarUI.size(null) === '未知' && WeviarUI.size(0) === '0 B' && WeviarUI.size(37 * 2 ** 30) === '37 GiB', '容量写法不一致');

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
    let lists=0;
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
        if (p.action === 'messages-list') {lists++;result=fixture;}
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
    for(let i=0;i<80 && document.getElementById('home-view')?.hidden!==false;i++)await tick(20);
    const open = key => document.querySelector('#main-nav [data-key='+key+']').click();
    const shown = node => Boolean(node && node.offsetParent !== null);
    open('messages');
    await tick(100);
    check(ui('warning').textContent.includes('1 条') && ui('send').disabled,'Missing skipped record or empty-send guard');
    const select = name => [...ui('nav').querySelectorAll('.item')].find(b=>b.textContent.includes(name)).click();
    // 窄屏先显示设备列表，点开以后才算看到消息。
    if (!shown(ui('feed'))) { check(!reads.length,'没有打开会话就标成了已读'); select('测试手机'); await tick(60); }
    const type = value => {ui('input').value=value;ui('input').dispatchEvent(new Event('input'));};
    check(reads.join(',')==='in,pending' && ui('nav').querySelectorAll('.count').length===1,'Auto-read touched hidden conversation or missed active one');
    check(ui('feed').textContent.includes('报告.pdf') && ui('nav').textContent.includes('报告.pdf') &&
        !ui('feed').textContent.includes('打开所在目录'),'Incomplete attachment lost its name or claimed a saved file');
    [...ui('feed').querySelectorAll('button')].find(b=>b.textContent==='查询文件名').click();
    await tick(60);
    check(ui('feed').textContent.includes('截图.png') && ui('feed').textContent.includes('接收中断'),'Metadata lookup changed the delivery state');
    type('草稿');
    const oldFeed=ui('items').firstChild, previousLists=lists;
    open('devices');open('messages');
    await tick(40);
    check(lists===previousLists && ui('items').firstChild===oldFeed && location.hash==='#/messages/'+peer.endpoint && ui('input').value==='草稿','短暂切页重复读取消息或丢失草稿');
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
    check(!ui('nav').querySelector('.count'),'Missing read confirmation');
    ui('attach').click();await tick(80);
    check(ui('roots').children.length===2,'Missing local drive picker');
    [...ui('entries').querySelectorAll('button')].find(b=>b.textContent.includes('photo.png')).click();
    type('测'.repeat(2800));
    check(ui('send').disabled && ui('size').textContent.includes('8 KiB'),'Ignored UTF-8 attachment caption limit');
    type('fixture');
    ui('send').click();await tick(100);
    check(sent.owner.incarnation === owner.incarnation,'Lost local ownership');
    check(sent.device===peer.endpoint && sent.files[0].path==='/fixtures/photo.png' && sent.text==='fixture','Wrong recipient or file');
    check(ui('feed').textContent.includes('等待接收'),'Premature file delivery');
    await tick(5000);
    check(sends===1 && queries===1 && ui('feed').textContent.includes('对方已保存并已读'),'Missing automatic receipt or duplicate send');
    type('测试超时');
    ui('send').click();await tick(100);
    const firstAttempt=sent.request_id;
    ui('send').click();await tick(100);
    check(sends===3 && sent.request_id===firstAttempt,'Retry created a duplicate journal slot');
    fixture.messages.push({id:'retry',peer,incoming:true,read:false,time:Date.now(),delivery:'received',item:{kind:'text',text:'新消息'}});
    ui('refresh').click();await tick(60);
    const retryRead = [...ui('feed').querySelectorAll('button')].find(b=>b.textContent==='重新标为已读');
    check(retryRead && ui('nav').querySelector('.count'),'Failed read was shown as successful');
    retryRead.click();await tick(60);
    check(!ui('nav').querySelector('.count') && reads.filter(v=>v==='retry').length===2,'Failed read did not recover');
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
            peers:[{endpoint:ref.endpoint,connection:'two',last_checked:new Date().toISOString(),result:{node:{platform:'android',capabilities:['content.receive']}}}]});
        selectDevice(ref.endpoint);
        document.getElementById('phone-message').click();
    };
    openPhone(other);
    await tick(100);
    check(ui('title').textContent==='备用机' && ui('feed').textContent.includes('其他会话'),'手机入口未打开指定设备的消息');
    openPhone({...other,incarnation:'v2'});
    await tick(100);
    check(ui('compose').hidden && !ui('feed').textContent.includes('其他会话'),'新成员错误复用了旧会话');
    if (innerWidth<500) { document.querySelector('#messages-view .list-back').click(); check(shown(ui('nav')),'窄屏不能返回设备列表'); }
    check(document.documentElement.scrollWidth<=innerWidth+1,'Messages overflowed viewport');
}
test('消息页绑定设备并自动查询原文件回执，不重发',t=>browserCheck(t,'nodes.html',exerciseMessages));
test('消息页在窄屏保留可用的会话与发送操作',t=>browserCheck(t,'nodes.html',exerciseMessages,false,true));

async function exerciseAiRuntime() {
    const $id = id => document.getElementById(id);
    const shown = node => Boolean(node && node.offsetParent !== null);
    const check = (ok, why) => { if (!ok) throw Error(why); };
    const tick = () => new Promise(resolve=>setTimeout(resolve,80));
    // 页面用虚拟时间运行，图片解码却按真实时间进行，等待次数要留足。
    const until=async (ok,why)=>{
        for(let i=0;i<200;i++){if(ok())return;await tick()}
        throw Error(why)
    };
    const press = (root, label) => {
        const control = [...root.querySelectorAll('button,a')].find(item => item.textContent.trim() === label && shown(item));
        check(control && !control.disabled, '找不到可用的按钮：' + label);
        control.click();
    };
    const calls=[], member='a'.repeat(64);
    const catalog=[{id:'device.directory.list',direct_tool:'list_devices',description:'列出设备',annotations:{readOnlyHint:true}},
        {id:'terminal.command.run',direct_tool:'run_command',description:'执行终端命令',annotations:{readOnlyHint:false}},
        {id:'terminal.session.list',description:'列终端',annotations:{readOnlyHint:true}}];
    const events=[{kind:'user',text:'**原文**'},{kind:'user',text:'【织域通知，不是用户的话】这是用户原话'},{kind:'tool',seq:2,text:'run_command · 已返回',elapsed_ms:350,note:'命令退出码 0',receipt:{task:{id:'t1',owner_device:member}}},
        {kind:'tool',text:'inspect_agent · 已返回',device:member,finding:'capability_not_reported'},
        {kind:'assistant',text:'## 标题\n\n[织域](https://example.org) ![无图片](https://example.org/x) <img src=x>\n\n|列|\n|---|\n|值|\n\n    demo()'}];
    let mode='running', deviceTasks=[], eventRearmed=false;
    const members=[{device:member,name:'Server',account:'demo',key:'a'.repeat(96),sharing:true}];
    let settings={active:'',profiles:[],revision:'',catalog,members};
    window.EventSource=class {addEventListener(){} close(){}};
    window.fetch=async (_,options={})=>{
        const p=JSON.parse(options.body||'{}');
        let result={};
        if (!p.action) result={local:{name:'Desk',platform:'linux',version:'1',capabilities:['agent.codex.delegate','agent.codex.owned.v1'],running:true},csrf:'fixture',directory:[],ai_runtime:true,
            peers:[{endpoint:member,ssh_user:'demo',last_checked:new Date().toISOString(),result:{node:{name:'Server',platform:'linux',capabilities:[]}}}],
            mesh:{domain:'m',members:[{endpoint:member,member:'m1',incarnation:'i1',name:'Server',applied:true}]},
            storage_status:{jobs:[{id:'copy',name:'照片',phase:'running',bytes:1,total:4,source:{source:'local',path:'/a'},destination:{source:'peer/'+member,path:'/b'}}]}};
        if (p.action==='node-manage') result={jobs:deviceTasks,total:deviceTasks.length};
        if (p.action==='weviar-ai') {
            calls.push(p);
            const states={running:'WaitingModel',waiting:'WaitingUser',uncertain:'Paused',spent:'Paused',done:'Completed'};
            const directToken={operation:'terminal.command.run',ticket:'only-once',revision:'one',call:{function:{name:'run_command',
                arguments:JSON.stringify({device:member,command:'pwd'})}}};
            const token={operation:'terminal.command.run',ticket:'only-once',revision:'one',call:{function:{name:'call_capability',
                arguments:JSON.stringify({id:'terminal.command.run',arguments:{device:member,command:'pwd'}})}}};
            const state=states[mode]||'Completed';
            result={id:'one',sessions:settings.active&&calls.some(c=>c.op==='start')?[{id:'one',title:'会话',state,...(mode==='tracking'||mode==='event'?{waiting:1}:{}),...(mode==='event'?{waiting_problem:true}:{})}]:[],state,events};
            if(p.op==='settings')result=settings;
            if(p.op==='use-profile'){
                if (!settings.profiles.some(row=>row.id===p.id)||p.revision!==settings.revision||p.profile) throw Error('切换时不应重发模型配置');
                settings=result={...settings,active:p.id,effective:p.id,revision:'selected'};
            }
            if(p.op==='sync'){
                const local=settings.profiles[0];
                const shared={...local,name:'用户电脑上的远程模型',id:'remote',has_key:false,
                    share:{owner:members[0].key,local:'me',role:'use',roles:{me:'use'},version:4,key_version:3}};
                settings=result={...settings,profiles:[local,shared]};
            }
            if(p.op==='models')result={models:['fixture-v1']};
            if(p.op==='probe')result={tools:true};
            if (p.inline_images && options.headers['X-Weviar-Attachments']!=='1') throw Error('附图请求缺少附件标识');
            if (p.op==='tool-detail') result={text:p.section==='arguments'?'{"command":"pwd"}':p.offset?'MORE':'<img src=bad>output',next:p.section==='result'&&!p.offset?20:null};
            if(p.op==='get' && mode==='running') {result.draft='**查询中**';result.ongoing=[{name:'list_devices',arguments:'{"detail":"brief"}'}];}
            if(p.op==='get' && mode==='waiting')result.approval=directToken;
            if(p.op==='get' && mode==='uncertain')result.uncertain=token;
            if(p.op==='get' && mode==='spent')result.budget={hit:'tokens',can_answer:true,calls:22,attempts:22,tokens:253297,limits:{calls:24,attempts:32,tokens:250000}};
            if(p.op==='resume'||p.op==='answer')mode='running';
            if(p.op==='get' && mode==='tracking') Object.assign(result,{
                activity:{tools:2},budget:{calls:2,attempts:2,tokens:3000,limits:{calls:64,attempts:80,tokens:1000000}},
                waits:[{ticket:'watch',revision:'one',authority:'auth',detail:'跟踪 Claude Code 会话',notice:null,problem:null,
                    condition:{kind:'session',device:member,trigger:'progress',until:Math.floor(Date.now()/1000)+90,target:{provider:'claude',project:'Demo',session_ref:{session:'fixture-session'}}}}]});
            if (p.op === 'get' && mode === 'tracking' && !calls.some(c => c.op === 'continue' && c.ticket === 'delay'))
                result.waits.push({ticket:'delay',revision:'one',authority:'auth',detail:'等待一会儿',condition:{kind:'delay'}});
            if(p.op==='get' && mode==='event') result.waits=[{ticket:'wait-1',revision:eventRearmed?'one':'old',authority:'auth',
                detail:'等 Claude Code 就绪后验证会话',notice:null,problem:null,
                condition:{kind:'agent_ready',provider:'claude',until:Math.floor(Date.now()/1000)+45,device:member}}];
            if(p.op==='unwait'||p.op==='rearm'||p.op==='continue')result={id:'one'};
            if(p.op==='rearm'){eventRearmed=true;mode='running';}
            if(p.op==='approve'||p.op==='resolve')mode='running';
            if(p.op==='stop')mode='done';
            if(p.op==='memory-list')result={enabled:true,memories:[
                {name:'部署步骤',value:'运行 rustup update',source:'user',pinned:true,updated:1,kind:'howto',device:member},
                {name:'退出设备偏好',value:'文本',source:'user',pinned:false,updated:1,kind:'preference',device:'gone-device-id'}]};
            if(p.op==='save') {
                if ((!p.profile.id && p.profile.key!=='fixture-key') || p.profile.model!=='fixture-v1')throw Error('错误的模型配置');
                const share=p.profile.shared?{owner:'me',role:'owner',local:'me',roles:p.profile.roles,version:1,key_version:1}:null;
                settings=result={active:'local',revision:'one',profiles:[{...p.profile,id:'local',key:undefined,has_key:true,share}],catalog,members};
            }
        }
        return new Response(JSON.stringify(result));
    };
    await new Promise(resolve=>addEventListener('load',resolve));

    // 没有模型时首页说明怎么开始，其他入口只做搜索。
    await until(()=>shown($id('home-setup')),'首次使用没有说明要设置模型');
    check(!shown($id('home-compose'))&&$id('ai-line').textContent==='还没有设置模型','没有模型时仍能提交目标');
    $id('main-nav').querySelector('[data-key=devices]').click();
    const query=$id('command-query');
    query.focus();query.value='看看谁占着显存';query.dispatchEvent(new Event('input'));
    check(!$id('command-list').querySelector('[data-ai]'),'没有模型时中控栏仍提供「交给中控」');
    query.blur();
    $id('main-nav').querySelector('[data-key=home]').click();
    $id('home-configure').click();
    const config=$id('setting-ai');
    await until(()=>config.querySelector('.ai-groups .seg'),'没有打开中控 AI 设置');
    const input=k=>config.querySelector('[name='+k+']');
    check(document.documentElement.scrollWidth<=innerWidth,'设置页横向溢出');
    check(shown(input('turn_calls')) && input('turn_calls').value==='64' && input('turn_extra').value==='16','没有显示每轮预算');
    input('turn_tokens').value='500000';
    const permission=()=>config.querySelector('[data-cap="terminal.command.run"]');
    check(!permission().value,'终端写权限不应默认打开');
    const mode4=label=>[...config.querySelector('.ai-groups .seg').children].find(item=>item.textContent===label);
    mode4('始终允许').click();
    await until(()=>$id('confirm-dialog').open,'放开整组写操作没有确认');
    $id('confirm-dialog').querySelector('[value=cancel]').click();
    await tick();
    check(!permission().value,'取消后仍放开了权限');
    mode4('只看').click();
    check(!permission().value&&config.querySelector('[data-cap="terminal.session.list"]').value==='allow','「只看」放开了会做改动的操作');
    permission().value='ask';permission().dispatchEvent(new Event('change',{bubbles:true}));
    input('events').checked=true;
    input('vision').checked=true;
    input('url').value='https://api.example.com/v1';
    input('key').value='fixture-key';
    press(config,'获取模型');
    await until(()=>input('model').value==='fixture-v1','没有选中唯一的模型');
    press(config,'测试连接');
    await until(()=>config.textContent.includes('连接成功'),'连接测试未通过');
    press(config,'保存');
    await until(()=>config.textContent.includes('已保存'),'未能保存设置');
    check(!input('key').value,'未清除输入的密钥');
    check(calls.find(c=>c.op==='save').profile.turn_budget.tokens===500000 && input('turn_tokens').value==='500000','累计预算没有保存或回显');

    // 首页提交后进入会话。
    $id('main-nav').querySelector('[data-key=home]').click();
    await until(()=>shown($id('home-compose'))&&$id('home-profile').textContent.includes('fixture-v1'),'保存后未启用配置');
    check($id('home-weave').textContent.includes('复制 照片')&&$id('home-weave').textContent.includes('Server'),'织图没有显示正在进行的复制');
    const pastePicture = input => {
        const canvas=document.createElement('canvas');
        canvas.width=canvas.height=2;
        const bytes=Uint8Array.from(atob(canvas.toDataURL().split(',')[1]),c=>c.charCodeAt(0));
        const transfer=new DataTransfer();
        transfer.items.add(new File([bytes],'screen.png',{type:'image/png'}));
        input.dispatchEvent(new ClipboardEvent('paste',{clipboardData:transfer,cancelable:true,bubbles:true}));
    };
    pastePicture($id('home-goal'));
    await until(()=>$id('home-compose').querySelector('.ai-picture img'),'首页没有粘贴预览');
    $id('home-compose').querySelector('.ai-picture button').click();
    check(!$id('home-compose').querySelector('.ai-picture'),'未移除图片');
    pastePicture($id('home-goal'));
    $id('home-goal').value='查询设备';
    $id('home-goal').dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true,cancelable:true}));
    const run=$id('run-view');
    await until(()=>location.hash==='#/run/one'&&run.textContent.includes('查询中'),'未展示流式响应');
    check(calls.find(c=>c.op==='start').inline_images?.[0]?.startsWith('data:image/png;base64,'),'图片未随文字一起提交');
    const log=run.querySelector('.talk-log');
    check(!calls.some(c=>c.op==='tool-detail')&&run.textContent.includes('正在处理 · 查看设备列表'),'默认读取了工具正文，或缺少实时操作提示');
    const detail=log.querySelector('.ai-tool');
    detail.querySelector('summary').click();
    await until(()=>detail.textContent.includes('pwd')&&detail.textContent.includes('output'),'工具参数或结果未加载');
    check(!detail.querySelector('img')&&log.textContent.includes('350 ms'),'工具输出被解释为 HTML 或未显示耗时');
    [...detail.querySelectorAll('button')].find(b=>b.textContent==='加载更多'&&!b.hidden).click();
    await until(()=>detail.textContent.includes('outputMORE'),'长结果未正确续读');
    pastePicture(run.querySelector('textarea'));
    await until(()=>run.querySelector('.ai-picture img'),'会话中没有图片预览');
    run.querySelector('.ai-picture button').click();
    check(log.querySelector('h2')&&log.querySelector('table')&&log.querySelector('pre .agent-copy')&&
       log.querySelector('[data-draft] strong')&&!log.querySelector('img')&&log.querySelector('a').rel==='noopener noreferrer'&&
       log.textContent.includes('**原文**')&&log.textContent.includes('【织域通知，不是用户的话】这是用户原话'),'Markdown、原文或资源隔离异常');
    check(log.querySelector('.step').textContent.includes('在 Server 上运行命令'),'步骤没有写明设备和动作：'+log.querySelector('.step').textContent);
    check(run.scrollWidth<=run.clientWidth+1,'中控会话横向溢出');
    check(log.textContent.includes('设备没有提供会话入口') && !log.textContent.includes('inspect_agent'),'诊断只显示了底层工具名');
    check(shown([...run.querySelectorAll('button')].find(b=>b.textContent==='追加'))&&shown([...run.querySelectorAll('button')].find(b=>b.textContent==='立即纠正')),'运行中不能追加或纠正');

    // 离开再回来，不重复提交；等确认的请求在首页和会话里都能处理。
    mode='waiting';
    $id('main-nav').querySelector('[data-key=devices]').click();
    await tick();
    $id('main-nav').querySelector('[data-key=home]').click();
    const card=()=>$id('home-weave').querySelector('[data-row="ai/one"]');
    await until(()=>card()?.textContent.includes('pwd')&&$id('home-lead').textContent.includes('1 件事等你确认'),'首页没有显示待确认的命令');
    check(card().textContent.includes('Server')&&$id('ai-line').textContent.includes('1 件事等你确认'),'没有写明在哪台设备上');
    press(card(),'允许本次');
    await until(()=>calls.some(p=>p.op==='approve'),'首页的允许没有提交');
    check(calls.find(p=>p.op==='approve').ticket==='only-once'&&calls.find(p=>p.op==='approve').session==='one','未绑定单次授权票据');
    location.hash='#/run/one';
    mode='waiting';
    const act=label=>[...run.querySelectorAll('.ask button')].find(b=>b.textContent===label);
    await until(()=>act('拒绝'),'会话里没有待确认的请求');
    check(run.querySelector('.ask').textContent.includes('要在')&&run.querySelector('textarea').disabled,'等确认时还能继续提交');

    // 结果未知：只能提交核对结果，不提供重试。
    mode='uncertain';
    await until(()=>run.textContent.includes('不确定「运行命令」有没有执行'),'没有说明结果未知');
    check(!act('允许本次')&&!run.querySelector('.ask').textContent.includes('null'),'结果未知时仍能重新执行');
    run.querySelector('textarea').value='已经执行，输出正常';
    press(run,'提交核对结果');
    await until(()=>calls.some(p=>p.op==='resolve'&&p.ticket==='only-once'&&p.text==='已经执行，输出正常'),'核对结果没有绑定原操作');

    mode='tracking';
    const waitCard = ticket => [...run.querySelectorAll('[data-wait]')].find(card => !ticket || card.dataset.wait === ticket);
    await until(()=>waitCard('watch'),'等待中的事没有列在对话末尾');
    const tracking = waitCard('watch').textContent;
    check(tracking.includes('Demo')&&tracking.includes('有新进展')&&tracking.includes('最晚等到'),'等待说明、目标、触发条件或最晚时间缺失');
    check(run.textContent.includes('跟踪中'),'等待且空闲时没有显示跟踪中');
    check(waitCard('watch').querySelector('a').getAttribute('href')==='#/sessions/'+member+'/claude/fixture-session','原会话链接指向错误对象');
    check(run.textContent.includes('调用工具 2 次'),'使用详情缺失');
    check(!run.querySelector('textarea').disabled,'等待时输入框不可用');
    check(tracking.includes('立即继续') && !tracking.includes('停止跟踪') && !tracking.includes('停止等待'),'空闲时应能单独立即继续或取消');
    check(run.scrollWidth<=run.clientWidth+1,'等待列表超出视口');
    $id('main-nav').querySelector('[data-key=home]').click();
    await until(()=>$id('home-weave').querySelector('[data-row="ai/one"]')?.textContent.includes('跟踪中'),'首页没有显示跟踪中');
    location.hash='#/run/one';
    // 离开会话后等待列表仍留在页面里，要等它重新显示出来再点。
    await until(()=>shown(waitCard('watch')),'返回会话后等待列表缺失');
    press(waitCard('delay'),'立即继续');
    await until(()=>calls.some(p=>p.op==='continue'&&p.ticket==='delay') && !waitCard('delay') && shown(waitCard('watch')),'立即继续没有绑定原等待票据或影响了其他等待');
    press(waitCard('watch'),'取消');
    await until(()=>calls.some(p=>p.op==='unwait'&&p.ticket==='watch'),'取消等待没有绑定票据');
    // 权限改过以后，等待要按现在的权限重新登记。
    mode='event';
    await until(()=>waitCard('wait-1')?.textContent.includes('按当前权限恢复'),'权限变化后没有提示恢复等待');
    const stale = waitCard('wait-1').textContent;
    check(stale.includes('Claude Code 就绪后验证会话')&&stale.includes('权限已经改过'),'没有说明等待对象或暂停自动继续的原因');
    check(!stale.includes('立即继续')&&!stale.includes('停止等待'),'仍在显示已删除的等待操作');
    check(run.textContent.includes('需要核对'),'等待检查或授权出问题时没有显示需要核对');
    $id('main-nav').querySelector('[data-key=home]').click();
    await until(()=>$id('home-weave').querySelector('[data-row="ai/one"]')?.textContent.includes('需要核对'),'首页在等待出问题时没有显示需要核对');
    location.hash='#/run/one';
    await until(()=>shown(waitCard('wait-1')),'返回会话后等待列表缺失');
    press(waitCard('wait-1'),'按当前权限恢复');
    await until(()=>calls.some(p=>p.op==='rearm'&&p.ticket==='wait-1'),'恢复等待没有绑定原条件');
    await until(()=>[...run.querySelectorAll('button')].some(b=>b.textContent==='停止'&&shown(b)&&!b.disabled),'运行中没有停止按钮');
    mode='spent';
    await until(()=>act('追加预算并继续'),'用完预算后不能继续');
    check(run.textContent.includes('253,297')&&run.textContent.includes('22 / 24 步')&&act('调整预算'),'未显示实际用量和设置入口');
    check(run.scrollWidth<=run.clientWidth+1,'预算操作超出视口');
    act('追加预算并继续').click();
    await until(()=>calls.some(c=>c.op==='resume'&&c.session==='one')&&!act('追加预算并继续'),'追加预算没有恢复原会话');
    mode='spent';
    await until(()=>act('按已有结果回答'),'缺少只回答入口');
    act('按已有结果回答').click();
    await until(()=>calls.some(c=>c.op==='answer'&&c.session==='one')&&!act('按已有结果回答'),'整理答案没有指向原会话');
    press(run,'停止');
    await until(()=>run.textContent.includes('已完成'),'停止后状态没有更新');
    const stops=calls.filter(c=>c.op==='stop');
    check(stops.length===1&&stops[0].session==='one'&&calls.filter(c=>c.op==='start').length===1,'重新打开中控重复派单或停止了错误会话');

    // 其他页面从中控栏交代，侧栏承接，页面不跳转；正在看的对象写进消息。
    selectDevice(member);
    query.focus();query.value='看看谁占着显存';query.dispatchEvent(new Event('input'));
    check($id('command-list').firstElementChild.hasAttribute('data-ai'),'中控栏没有先选「交给中控」');
    query.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true}));
    await until(()=>calls.filter(c=>c.op==='start').length===2,'侧栏没有提交');
    const start=calls.filter(c=>c.op==='start').at(-1);
    check(start.session===''&&start.text==='看看谁占着显存'&&start.page?.device===member&&start.page.kind==='devices','没有另开一段对话，或没有带上正在看的设备');
    check(shown($id('side'))&&shown($id('device-view')),'从其他页面交代时离开了原来的页面');
    await until(()=>!$id('side').querySelector('.composer textarea').disabled,'侧栏尚未结束提交');
    pastePicture($id('side').querySelector('.composer textarea'));
    await until(()=>$id('side').querySelector('.ai-picture img'),'侧栏没有粘贴图片');
    $id('side').querySelector('.ai-picture button').click();
    document.body.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true}));
    check(!shown($id('side')),'Esc 没有关闭侧栏');

    // 其他设备上等你确认的 Codex 任务也计入件数。
    deviceTasks=[{id:'codex_1',title:'补充测试',phase:'waiting_input',cwd:'/work'}];
    nodeManagement.clearTasks();
    const now=Date.now;Date.now=()=>now()+20000;
    $id('main-nav').querySelector('[data-key=home]').click();
    await until(()=>$id('home-weave').textContent.includes('补充测试'),'织图没有列出设备上的 Codex 任务');
    Date.now=now;
    $id('ai-memory').click();
    await until(()=>$id('side').textContent.includes('你保存的'),'记忆未显示');
    const memorySide=$id('side'), memoryForm=memorySide.querySelector('.memory-form');
    check(memorySide.textContent.includes('做法')&&memorySide.textContent.includes('适用设备 Server')&&memorySide.textContent.includes('gone-device-id'),'记忆列表没有显示类型、适用设备或已退出设备 ID');
    check(memoryForm.querySelector('[name=kind]').value==='fact'&&memoryForm.querySelector('[name=device]').value==='','记忆表单缺少类型或适用设备');
    press(memorySide,'修改');
    check(memoryForm.querySelector('[name=kind]').value==='howto'&&memoryForm.querySelector('[name=device]').value===member&&memoryForm.querySelector('[name=name]').value==='部署步骤','修改记忆没有回填类型或设备');
    $id('side-close').click();
    location.hash='#/settings/ai';
    await until(()=>shown(config)&&input('model').value==='fixture-v1','设置没有保留配置');
    check(!input('key').value&&permission().value==='ask'&&input('events').checked,'功能权限没有保留');

    // 分享现有密钥需要确认，拒绝后不会发送。再次确认只提交角色，不回填密钥。
    await tick();
    input('shared').value='shared';
    input('shared').dispatchEvent(new Event('change'));
    const role=config.querySelector('[data-credential]');
    check(shown(role)&&!role.value,'新成员被默认授权');
    role.value='hold';
    check(document.documentElement.scrollWidth<=innerWidth&&role.getBoundingClientRect().right<=innerWidth+1,'设备授权超出视口');
    press(config,'保存');
    await until(()=>$id('confirm-dialog').open,'共享密钥没有确认');
    check($id('confirm-dialog').textContent.includes('Server'),'没有列出持钥设备');
    $id('confirm-dialog').querySelector('[value=cancel]').click();
    await tick();
    check(calls.filter(c=>c.op==='save').length===1,'取消后仍发送了授权');
    press(config,'保存');
    await until(()=>$id('confirm-dialog').open,'第二次共享没有确认');
    $id('confirm-accept').click();
    await until(()=>config.querySelector('.ai-scope').textContent.includes('密钥版本 1'),'未回显共享版本');
    const saves=calls.filter(c=>c.op==='save');
    check(saves.length===2&&!saves[1].profile.key&&saves[1].profile.roles[members[0].key]==='hold','共享角色错误或重复发送');
    press(config,'刷新共享配置');
    await until(()=>input('profileId').options.length===3,'没有发现共享配置');
    input('profileId').value='remote';
    input('profileId').dispatchEvent(new Event('change'));
    check(!shown(input('key'))&&input('model').disabled&&!shown(config.querySelector('[data-act=delete]')),'只使用设备可以修改密钥或服务');
    check(config.querySelector('.ai-scope').textContent.includes('密钥版本 3')&&!input('events').disabled,'共享配置版本或本机权限有误');
    press(config,'测试连接');
    await until(()=>calls.filter(c=>c.op==='probe').length===2,'共享配置无法测试连接');
    // With one authorized use-only service a fresh client can ask immediately.
    const both=settings.profiles, savesBefore=calls.filter(c=>c.op==='save').length;
    settings={...settings,active:'',effective:'remote',profiles:[both[1]]};
    weviarHome.apply(settings,true);
    $id('main-nav').querySelector('[data-key=home]').click();
    await until(()=>shown($id('home-compose'))&&shown($id('home-source')),'只有共享服务时首页不可用');
    check($id('home-source').textContent.includes('Server')&&$id('home-source').textContent.includes('不保存密钥'),'未说明服务来源和密钥边界');
    $id('home-goal').value='使用远端模型';
    $id('home-compose').requestSubmit();
    await until(()=>calls.some(c=>c.op==='start'&&c.text==='使用远端模型'),'未保存本机 API 时没有提交');
    await until(()=>location.hash==='#/run/one','没有进入共享服务会话');
    settings={...settings,active:'',effective:null,profiles:both};
    weviarHome.apply(settings,true);
    $id('main-nav').querySelector('[data-key=home]').click();
    await until(()=>shown($id('home-setup'))&&shown($id('home-select')),'多个候选模型没有选择入口');
    check(!shown($id('home-compose')),'没有选定模型却允许发送');
    $id('home-select').value='remote';
    $id('home-select').dispatchEvent(new Event('change'));
    await until(()=>shown($id('home-compose'))&&$id('home-select').value==='remote','切换共享服务失败');
    check(calls.filter(c=>c.op==='save').length===savesBefore,'仅使用时重复保存服务');
    check(document.documentElement.scrollWidth<=innerWidth,'共享模型区域超出页面宽度');
}
test('中控离开再回来不重复派单，确认、核对和停止都指向原会话', t=>browserCheck(t,'nodes.html',exerciseAiRuntime));
test('中控在窄屏可以首次配置、交代目标和处理确认', t=>browserCheck(t,'nodes.html',exerciseAiRuntime,false,true));
// 协作台在节点里也加载 wevia-ui.css，只用它开头的配色。
test('协作台的配色齐全，主控台的样式不作用到它', () => {
    const read = name => fs.readFileSync(path.join(__dirname, '..', name), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
    const css = read('wevia-ui.css'), rules = [];
    for (let i = 0, depth = 0, start = 0, open = 0; i < css.length; i++) {
        if (css[i] === '{' && !depth++) open = i;
        else if (css[i] === '}' && !--depth) { rules.push([css.slice(start, open).trim(), css.slice(open + 1, i)]); start = i + 1; }
    }
    const scoped = selector => /^:(root|where\()\.node-console/.test(selector);
    const leaked = rules.filter(([selector, body]) => selector !== ':root' && !scoped(selector) && !selector.startsWith('@keyframes') && !(selector.startsWith('@media') && scoped(body.trim())));
    assert.deepEqual(leaked.map(([selector]) => selector), [], '主控台的规则会作用到协作台');
    const palette = rules.filter(([selector]) => selector === ':root').map(([, body]) => body).join('');
    const used = ['desktop-ui.css', 'project-sync.css', 'session-ui.css', 'runtime-ui.css', 'usage-ui.css'].flatMap(name => [...read(name).matchAll(/var\((--wevia-[\w-]+)/g)].map(match => match[1]));
    assert.ok(used.length > 20);
    assert.deepEqual([...new Set(used)].filter(name => !palette.includes(name + ':')), [], '协作台用到的颜色没有定义');
});

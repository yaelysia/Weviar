'use strict';

const $ = id => document.getElementById(id);
const STORE = 'workbench.console.v1';
const DEVICE = 'devices';
const SETTINGS = 'settings';
const STORAGE = 'storage';
const MESSAGES = 'messages';
const AGENTS = 'agents';
const PROJECTS = 'projects';
const LOCAL = 'local';
const OVERVIEW = 'overview';
const CLOUD = 'cloud';
const endpointPattern = /^[a-f0-9]{64}$/i;
const pages = [
    [OVERVIEW, '资源总览', 'overview'], [DEVICE, '设备', 'computer'], [PROJECTS, '项目', 'folder'],
    [AGENTS, 'Agent', 'bot'], [STORAGE, '存储', 'storage'], [MESSAGES, '消息', 'message'], [CLOUD, '云盘管理', 'cloud'], [SETTINGS, '本机设置', 'settings']
];
const workKinds = {terminal: 'SSH 终端', sessions: '终端会话'};
const capabilityNames = {'agent.claude-code': 'Claude Code', 'agent.codex': 'Codex'};
const platform = value => ({windows: 'Windows', linux: 'Linux', darwin: 'macOS'}[value] || '');
const route = value => ({direct: 'Iroh IP 直连', relay: 'Iroh 公共中继', member_relay: '织域成员中转'}[value] || '未报告');
const time = value => Number.isFinite(Date.parse(value)) ? new Date(value).toLocaleString() : '尚未记录';
const resourceNumber = new Intl.NumberFormat('zh-CN', {maximumFractionDigits: 1});
const recent = stamp => {
    const age = Date.now() - Date.parse(stamp);
    return age >= 0 && age < 120000;
};
const fresh = peer => recent(peer.last_checked);
const channelNames = {management:'管理', storage:'存储', messages:'消息', control:'手机控制', probe:'探测'};
const confirmed = peer => recent(peer?.confirmed_at) && channelNames[peer?.confirmed_via];
const keyFor = tab => tab.kind + ':' + tab.endpoint;

let snapshot;
let devices = new Map();
let reading;
let operation = '';
let exitStatus = '';
let connectionError = '';
let nextRead = 0;
let portValue;
let renderedDevice;
let installedVersion;
let updateInProgress = false;
let settingCategory = 'ssh', railClosed = false, deviceDetails = true;
const selectedSessions = new Map();
const settingCategories = [
    ['name','设备名称','computer','设置其他成员看到的本机名称。'],
    ['ssh','SSH 接入','shield','管理本机 SSH 业务接入及端口。'],
    ['members','织域成员','link','加入或退出织域，查看成员与本机授权状态。'],
    ['agent','Agent 接入','bot','管理本机 Agent 的接入地址及兼容 Skill。'],
    ['claude','Claude Code','code','检测本机执行账户的 Claude Code 和登录状态。'],
    ['updates','织域更新','refresh','检查并安装此设备的织域更新。'],
];
const startupCategory = ['startup','启动与服务','power','管理当前 Windows 账户的启动偏好和本机节点服务。'];
const aiCategory = ['ai','中控 AI','bot','配置本机使用的模型服务和可查询的织域数据。'];
const rendered = new Map();
const terminalResults = new Map();
const sessionPanels = new Map();
let choosingTerminal = false;

function readLayout() {
    const fallback = {selected: '', active: OVERVIEW, tabs: []};
    try {
        const data = JSON.parse(localStorage.getItem(STORE));
        if (!data || !Array.isArray(data.tabs)) return fallback;
        const tabs = [];
        for (const row of data.tabs) {
            if (!row || typeof row.kind !== 'string' || !Object.hasOwn(workKinds, row.kind)
                || typeof row.endpoint !== 'string'
                || (!endpointPattern.test(row.endpoint) && !(row.kind === 'sessions' && row.endpoint === LOCAL))) continue;
            if (tabs.some(tab => keyFor(tab) === keyFor(row))) continue;
            tabs.push({kind: row.kind, endpoint: row.endpoint, label: String(row.label || '')});
        }
        return {
            selected: typeof data.selected === 'string' ? data.selected : '',
            active: [SETTINGS, STORAGE, MESSAGES, PROJECTS, AGENTS, OVERVIEW, CLOUD, DEVICE].includes(data.active) || tabs.some(tab => keyFor(tab) === data.active) ? data.active : DEVICE,
            tabs
        };
    } catch {
        return fallback;
    }
}

const layout = readLayout();

function saveLayout() {
    try { localStorage.setItem(STORE, JSON.stringify(layout)); } catch {}
}

function create(tag, text, className) {
    const element = document.createElement(tag);
    if (text) element.textContent = text;
    if (className) element.className = className;
    return element;
}

function show(id, message, tone = 'good') {
    if (id === 'operation-message') {
        if (message) WeviarUI.toast(message, tone);
        return;
    }
    const element = $(id);
    if (element.textContent !== (message || '')) element.textContent = message || '';
    element.hidden = !message;
}

function updateList(id, values, build) {
    const stamp = JSON.stringify(values);
    if (rendered.get(id) === stamp) return;
    $(id).replaceChildren(...build());
    rendered.set(id, stamp);
}

function button(label, callback, className = '') {
    const element = create('button', label, className);
    element.type = 'button';
    element.addEventListener('click', callback);
    return element;
}

// Fixed local SVG paths only. Names, paths and all server strings use textContent.
const consoleIcons = {
    phone: '<rect x="6" y="2" width="12" height="20" rx="2.5"/><path d="M10 5h4m-3 14h2"/>',
    battery: '<rect x="2" y="6" width="18" height="12" rx="2"/><path d="M23 10v4M6 10v4m4-4v4m4-4v4"/>',
    signal: '<path d="M4 20v-3m5 3v-8m6 8V8m5 12V4"/>',
    message:'<path d="M5 4h14a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H9l-6 4V6a2 2 0 0 1 2-2Z"/><path d="M8 9h8M8 13h5"/>',
    overview: '<rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/>',
    cloud: '<path d="M6.5 19a4.5 4.5 0 0 1-.4-8.98A6 6 0 0 1 17.6 8.3 4 4 0 0 1 18 19Z"/>',
    storage: '<ellipse cx="12" cy="5.5" rx="8" ry="3"/><path d="M4 5.5v6c0 4 16 4 16 0v-6M4 11.5v6c0 4 16 4 16 0v-6"/>',
    computer: '<rect x="3" y="4" width="18" height="13" rx="1.5"/><path d="M12 17v4m-5 0h10"/>',
    terminal: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="m7 9 3 3-3 3m6 0h4"/>',
    code: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="m9 8-4 4 4 4m6-8 4 4-4 4m-1-10-4 12"/>',
    bot: '<rect x="4" y="7" width="16" height="13" rx="3"/><path d="M12 4v3m-5 6h.01m10 0h.01M8 17h8M1 11v5m22-5v5"/>',
    link: '<path d="m10 7 2-2a5 5 0 0 1 7 7l-4 4m-5 1-2 2a5 5 0 0 1-7-7l4-4m3 8 8-8"/>',
    shield: '<path d="m12 3-8 3v6c0 5 8 9 8 9s8-4 8-9V6zM8 12l3 3 5-6"/>',
    settings: '<circle cx="12" cy="12" r="3"/><path d="M9 3h6l1 3 3 1 2 5-2 3-1 3-3 3H9l-3-3-1-3-2-3 2-5 3-1z"/>',
    refresh: '<path d="M20 7v5h-5M4 17v-5h5M5.5 7a8 8 0 0 1 14 0M18.5 17a8 8 0 0 1-14 0"/>',
    folder: '<path d="M3 6h7l2 3h9v12H3z"/>',
    plus: '<path d="M12 5v14M5 12h14"/>',
    edit: '<path d="m5 15 10-10 4 4L9 19H5v-4ZM13 7l4 4"/>',
    sidebar: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M9 4v16"/>',
    details: '<path d="M8 5h13M8 12h13M8 19h13M3 5h1M3 12h1M3 19h1"/>',
    back: '<path d="m14 5-7 7 7 7M7 12h14"/>',
    power: '<path d="M12 3v9M7 5a9 9 0 1 0 10 0"/>',
    copy: '<rect x="8" y="8" width="12" height="13" rx="2"/><path d="M16 8V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v11a2 2 0 0 0 2 2h3"/>',
    stop: '<rect x="6" y="6" width="12" height="12" rx="1"/>',
    external: '<path d="M13 4h7v7m0-7-10 10m7-1v6H5V7h6"/>',
};
function consoleIcon(name) {
    const span = create('span', '', 'ui-icon ' + name);
    span.innerHTML = '<svg viewBox="0 0 24 24" aria-hidden="true">' + (consoleIcons[name] || consoleIcons.computer) + '</svg>';
    return span;
}
function decorateButton(control, icon) {
    const label = control.textContent;
    control.replaceChildren(consoleIcon(icon), create('span', label));
    return control;
}
function toolButton(label, icon, callback, className = '') {
    return decorateButton(button(label, callback, className), icon);
}
async function copyValue(value, fallback) {
    if (!value) return;
    try {
        await navigator.clipboard.writeText(value);
        show('operation-message', '已复制。');
    } catch {
        if (fallback) { fallback.focus(); fallback.select(); }
        show('operation-message', '无法访问剪贴板，请手动复制。', 'warn');
    }
}
function fact([label, value, full]) {
    const element = create('div', '', full ? 'full' : '');
    const content = create('dd', '', full ? 'mono' : '');
    content.append(create('span', value || '—'));
    if (full && value && /^[a-f0-9]{64}$/i.test(value)) {
        const copy = toolButton('', 'copy', () => copyValue(value));
        copy.title = '复制设备 ID';
        copy.setAttribute('aria-label', copy.title);
        content.append(copy);
    }
    element.append(create('dt', label), content);
    return element;
}

function findPeer(endpoint) {
    return snapshot?.peers.find(peer => peer.endpoint === endpoint);
}

function indexDevices(panel) {
    const directory = new Map((panel.directory || []).map(device => [device.id, device]));
    const peers = new Map(panel.peers.map(peer => [peer.endpoint, peer]));
    const rows = new Map();
    for (const member of panel.mesh?.members || []) {
        const id = member.endpoint;
        const peer = peers.get(id);
        const name = member.local ? panel.local.name : peer?.result?.node?.name || peer?.last_node?.name;
        rows.set(id, {...directory.get(id), ...member, id, name: name || member.name || id.slice(0, 12)});
    }
    const pending = new Set(panel.mesh?.migration_pending || []);
    for (const peer of panel.peers) {
        if (rows.has(peer.endpoint) || (panel.mesh && !pending.has(peer.endpoint))) continue;
        const known = directory.get(peer.endpoint) || peer.result?.node || peer.last_node;
        rows.set(peer.endpoint, {...known, id: peer.endpoint, name: known?.name || peer.name || peer.endpoint.slice(0, 12)});
    }
    return rows;
}

function sharedDevice(endpoint) {
    return devices.get(endpoint);
}

function clearChangedConnections(previous, next) {
    const peers = new Map(next.peers.map(peer => [peer.endpoint, peer]));
    const connections = new Map((next.storage_devices || []).map(source => [source.id, source.connection]));
    const oldConnections = new Map((previous?.storage_devices || []).map(source => [source.id, source.connection]));
    const generations = new Map((next.mesh?.members || []).map(member => [member.endpoint, member]));
    const stale = new Set((previous?.mesh?.members || []).filter(member =>
        member.incarnation !== generations.get(member.endpoint)?.incarnation
        || member.member !== generations.get(member.endpoint)?.member).map(member => member.endpoint));
    for (const peer of previous?.peers || []) {
        const current = peers.get(peer.endpoint);
        const oldConnection = peer.connection || oldConnections.get('peer/' + peer.endpoint);
        const changed = oldConnection && oldConnection !== (current?.connection || connections.get('peer/' + peer.endpoint));
        if (!current || current.ssh_user !== peer.ssh_user || changed) stale.add(peer.endpoint);
    }
    for (const endpoint of stale) {
        terminalResults.delete(keyFor({kind: 'terminal', endpoint}));
        sessionPanels.delete(keyFor({kind: 'sessions', endpoint}));
        selectedSessions.delete(keyFor({kind: 'sessions', endpoint}));
    }
    if (stale.size && typeof CustomEvent === 'function') {
        document.dispatchEvent(new CustomEvent('wevia-connections-invalidated', {detail: stale}));
    }
}

function peerName(peer) {
    return sharedDevice(peer.endpoint)?.name || peer.result?.node?.name || peer.name
        || layout.tabs.find(tab => tab.endpoint === peer.endpoint)?.label || peer.endpoint.slice(0, 12);
}

function isPhone(peer, device) {
    const node = peer?.result?.node || peer?.last_node;
    if (node?.capabilities?.includes('android.screen.inspect')) return true;
    if (!peer?.ssh_user && !device?.ssh_user && (peer?.native_access || device?.native)) return true;
    const os = node?.platform || device?.platform;
    return os === 'android';
}

function peerState(peer) {
    const channel = confirmed(peer);
    if (channel && (!fresh(peer) || !peer.result?.node)) {
        return {label: channel + '可用', tone: 'good', hint: time(peer.confirmed_at) + ' 已收到' + channel + '响应，资源仍按上次采样显示。'};
    }
    if (peer.checking && !(fresh(peer) && peer.result?.node)) return {label:'正在探测', tone:'warn', hint:'正在核对设备连接。'};
    const phone = isPhone(peer, sharedDevice(peer.endpoint));
    if (!peer.last_checked) return {label: '尚未探测', tone: 'none', hint: phone ? '请在手机上启动织域，再重新探测。' : '可以探测连接，也可以直接尝试打开终端。'};
    if (!fresh(peer)) return {label: '状态待更新', tone: 'warn', hint: '上次探测结果已过期。重新探测可确认设备当前状态。'};
    if (peer.result?.node) return {label: '在线', tone: 'good', hint: peer.result.message || ''};
    if (peer.result?.unavailable === 'local_native_disabled') return {label:'本机未启用接入',tone:'warn',hint:peer.result.message};
    if (phone) return {label:'离线',tone:'error',hint:'请检查手机网络、持续连接与系统后台活动设置。'};
    if (peer.result?.ssh_connected) {
        return {label: '仅 SSH 可达', tone: 'warn', hint: peer.result.message || 'SSH 可以登录，尚未读到对端的节点信息。'};
    }
    return {label: '连接失败', tone: 'error', hint: '最近一次 SSH 探测失败。请核对对端接入状态、SSH 账号和公钥授权，再探测或重试。'};
}

function nativeFacts(trace) {
    if (!trace || !Number.isFinite(trace.total_us)) return [];
    const phases = {validate:'校验',queue:'排队',prepare:'准备',broker:'常驻端点',spawn:'独立拨号',member_relay:'中转验证',
        native_header:'通道头',tls:'认证',http:'建流',ready:'等待就绪',rpc:'请求',check:'复核',cleanup:'清理'};
    const summary = [channelNames[trace.lane], (trace.total_us / 1000).toFixed(1) + ' ms',
        trace.rpc_reused ? '复用 RPC' : trace.quic_reused ? '复用 QUIC' : '',
        trace.member_relay ? '成员中转' : trace.route === 'direct' ? '直连' : trace.route === 'relay' ? '中继' : '',
        trace.failed_at ? (phases[trace.failed_at] || '请求') + '失败' : '成功'].filter(Boolean);
    const steps = Object.entries(phases).filter(([key]) => Number.isFinite(trace.stages_us?.[key]))
        .map(([key, label]) => label + ' ' + (trace.stages_us[key] / 1000).toFixed(1));
    return [['最近原生请求', summary.join(' · ')], ['分段耗时 (ms)', steps.join(' / ')]];
}

function managementFacts(trace) {
    const ssh = trace?.ssh;
    if (!ssh || !Number.isFinite(trace.total_us)) return [];
    const ms = value => (value / 1000).toFixed(1) + ' ms';
    const method = ssh.fallback ? '兼容通道' : ssh.reused ? '复用 SSH' : '新建 SSH';
    return [['最近管理请求', [method, trace.route && route(trace.route), ms(trace.total_us)].filter(Boolean).join(' · ')],
        ['管理分段耗时', '排队 ' + ms(ssh.queue_us) + ' / 准备 ' + ms(ssh.setup_us) + ' / 收发 ' + ms(ssh.exchange_us)]];
}

function peerFacts(peer, includeId = true) {
    return [
        ['SSH 账号', peer.ssh_user],
        ['探测连接路径', peer.result ? route(peer.result.route) : '未确认'],
        ['最近探测', time(peer.last_checked)],
        ['探测最后连通', time(peer.last_seen)],
        ...(confirmed(peer) ? [['最近业务响应', confirmed(peer) + ' · ' + time(peer.confirmed_at)]] : []),
        ...managementFacts(peer.channels?.management?.timing),
        ...nativeFacts(peer.last_native_attempt),
        ['节点版本', peer.result?.node?.version],
        ...(includeId ? [['设备 ID', peer.endpoint, true]] : [])
    ];
}

function badge(id, state) {
    $(id).textContent = state.label;
    $(id).dataset.tone = state.tone;
}

function selectDevice(endpoint) {
    layout.selected = endpoint;
    layout.active = DEVICE;
    saveLayout();
    show('operation-message', '');
    render();
}

let fromSettings=DEVICE, fromCloud=STORAGE;
function activate(key) {
    if (key===SETTINGS && layout.active!==key) fromSettings=layout.active;
    if (key===CLOUD && layout.active!==key) fromCloud=layout.active;
    layout.active = key;
    saveLayout();
    show('operation-message', '');
    render();
}

function closeTab(key) {
    const index = layout.tabs.findIndex(tab => keyFor(tab) === key);
    if (index === -1) return;
    layout.tabs.splice(index, 1);
    terminalResults.delete(key);
    sessionPanels.delete(key);
    selectedSessions.delete(key);
    if (layout.active === key) layout.active = index > 0 ? keyFor(layout.tabs[index - 1]) : DEVICE;
    saveLayout();
    render();
    const active = $('workspace-tabs').querySelector('[aria-current="page"]');
    if (active) active.focus();
}

function openTab(kind, peer) {
    const tab = {kind, endpoint: peer.endpoint, label: peerName(peer)};
    const key = keyFor(tab);
    if (!layout.tabs.some(row => keyFor(row) === key)) layout.tabs.push(tab);
    layout.selected = peer.endpoint;
    activate(key);
    return key;
}

function canOpenClaude(peer, local = false) {
    const target = local ? snapshot.local : peer?.result?.node;
    return Boolean(target?.capabilities?.includes('agent.claude-code.console'));
}

function claudeLink(peer, local = false, currentProject) {
    const target = local ? {endpoint:LOCAL,name:snapshot.local.name || '本机'} : peer;
    const open = button('打开 Claude Code', () => {
        if (operation) return;
        const ref=currentProject?.();
        const tab = window.open('about:blank', '_blank');
        if (tab) tab.opener = null;
        perform({action:'claude-open', endpoint:target.endpoint, connection:target.connection}, result => {
            const url=new URL(result.url);
            if (ref?.project) url.searchParams.set('project',ref.project);
            if (ref?.session) url.searchParams.set('session',ref.session);
            if (tab && !tab.closed) tab.location.replace(url.href);
            else location.assign(url.href);
        }, error => {
            if (tab && !tab.closed) tab.close();
            show('operation-message', error, 'danger');
        });
    }, 'primary');
    open.disabled = Boolean(operation);
    return open;
}

function renderTabs() {
    $('local-settings').setAttribute('aria-current',layout.active===SETTINGS?'page':'false');
    const state = [...pages.filter(([key])=>![OVERVIEW,CLOUD,SETTINGS].includes(key)).map(([key, label, icon]) => ({key, label, icon})), ...layout.tabs.map(tab => {
        const peer = findPeer(tab.endpoint);
        const name = tab.endpoint === LOCAL ? snapshot?.local.name : sharedDevice(tab.endpoint)?.name;
        return {key: keyFor(tab), label: (name || (peer ? peerName(peer) : tab.label || tab.endpoint.slice(0, 12))) + ' · ' + workKinds[tab.kind]};
    })];
    updateList('workspace-tabs', state, () => state.map(row => {
        const group = create('div', '', 'tab-group');
        group.dataset.key = row.key;
        const tab = button(row.label, () => activate(row.key), 'tab');
        decorateButton(tab, row.icon || 'terminal');
        group.append(tab);
        if (!row.icon) {
            const close = button('×', () => closeTab(row.key), 'close-tab');
            close.setAttribute('aria-label', '关闭 ' + row.label);
            group.append(close);
        }
        return group;
    }));
    for (const group of $('workspace-tabs').children) {
        const selected = group.dataset.key === ({overview:DEVICE,cloud:STORAGE}[layout.active] || layout.active);
        group.dataset.selected = String(selected);
        group.children[0].setAttribute('aria-current', selected ? 'page' : 'false');
    }
}

function renderSidebar() {
    const chosen = layout.tabs.find(tab => keyFor(tab) === layout.active)?.endpoint || layout.selected;
    const localId = snapshot.directory_self || snapshot.local.endpoint;
    const shared = [...devices.values()].filter(device => device.id !== localId);
    const rows = [{
        id: LOCAL, identity: snapshot.directory_self || snapshot.local.endpoint || LOCAL, name: snapshot.local.name || '本机',
        note: [platform(snapshot.local.platform), '当前设备'].filter(Boolean).join(' · '),
        hint: '本机', group: 'local', tone: 'good'
    }, ...shared.map(device => {
        const peer = findPeer(device.id);
        const state = peer ? peerState(peer) : {label: '尚无连接采样', tone: 'none'};
        return {id: device.id, identity: device.id, name: device.name, tone: state.tone,
            group: device.incarnation ? 'members' : 'pending',
            hint: state.tone === 'good' ? ({direct: '直连', relay: '公共中继', member_relay: '成员中转'}[peer?.result?.route] || '在线')
                : state.tone === 'error' ? '离线' : state.label,
            note: [isPhone(peer, device) ? 'Android 手机' : platform(device.platform), state.label].filter(Boolean).join(' · ')};
    })].sort((left,right) => left.identity.localeCompare(right.identity));
    updateList('devices', rows, () => {
        const groups = [];
        for (const [key, label] of [['local','当前设备'],['members','织域成员'],['pending','等待迁入']]) {
            const group = create('section', '', 'device-group');
            const heading = create('div', label, 'rail-heading');
            const members = rows.filter(item => item.group === key);
            if (key === 'members') heading.append(create('span', String(members.length), 'rail-count'));
            group.append(heading);
            for (const row of members) {
                const control = button('', () => selectDevice(row.id), 'device-button' + (row.tone === 'error' ? ' offline' : ''));
                control.dataset.endpoint = row.id;
                control.setAttribute('aria-label', row.name + ' · ' + row.note);
                control.title = row.name + ' · ' + row.note;
                const marker = create('span', '', 'indicator');
                marker.dataset.tone = row.hint === '中继' ? 'warn' : row.tone;
                marker.setAttribute('aria-hidden', 'true');
                control.append(marker, create('span', row.name, 'device-label'), create('span', row.hint, 'device-hint'));
                group.append(control);
            }
            if (group.children.length > 1 || key === 'members') {
                if (key === 'members' && group.children.length === 1) group.append(create('p', '暂无其他成员', 'rail-empty quiet'));
                groups.push(group);
            }
        }
        return groups;
    });
    for (const group of $('devices').children) {
        for (const control of group.children) {
            if (control.dataset.endpoint) control.setAttribute('aria-pressed', String(control.dataset.endpoint === chosen));
        }
    }
}

function capability(title, description, action) {
    const row = create('div', '', 'capability');
    const content = create('div', '', 'cap-content');
    const kind = {'跨设备存储':'folder','持久终端':'terminal','终端会话':'terminal','SSH 终端':'link','Claude Code':'code','Codex':'bot',
        '项目同步':'folder','已绑定的同步协作台':'folder'}[title] || 'computer';
    const symbol = create('span', '', 'cap-icon');
    symbol.append(consoleIcon(kind));
    const text = create('div', '', 'cap-text');
    text.append(create('strong', title), create('p', description));
    content.append(symbol, text);
    row.append(content);
    if (action) row.append(action);
    return row;
}

function renderSettingNavigation() {
    const hasStartup = !!snapshot.autostart;
    const local = settingCategories.slice(0,2);
    if (hasStartup) local.push(startupCategory);
    else if (settingCategory === 'startup') settingCategory = 'updates';
    const agents = settingCategories.slice(2,5);
    if (snapshot.ai_runtime) agents.unshift(aiCategory);
    updateList('settings-nav', [settingCategories,hasStartup,snapshot.ai_runtime], () => [
        ['本机', local],
        ['设备与 Agent', agents],
        ['维护', settingCategories.slice(5)],
    ].map(([label, items]) => {
        const group = create('section', '', 'device-group');
        group.append(create('div', label, 'rail-heading'));
        for (const [key,title,icon] of items) {
            const control = button('', () => { settingCategory = key; render(); }, 'device-button');
            control.dataset.category = key;
            control.append(consoleIcon(icon), create('span', title, 'device-label'));
            group.append(control);
        }
        return group;
    }));
    for (const group of $('settings-nav').children) {
        for (const control of group.children) {
            if (control.dataset.category) control.setAttribute('aria-pressed', String(control.dataset.category === settingCategory));
        }
    }
    const categories = [...settingCategories, startupCategory, aiCategory];
    const [, title, icon, description] = categories.find(([key]) => key === settingCategory);
    $('settings-title').textContent = title;
    $('settings-crumb').textContent = title;
    $('settings-description').textContent = description;
    updateList('settings-icon', icon, () => [consoleIcon(icon)]);
    for (const [key] of categories) $('setting-' + key).hidden = key !== settingCategory;
    // Older nodes and platforms without a login setting keep their original service controls.
    const parent = $(hasStartup ? 'setting-startup' : 'setting-updates');
    if ($('local-service').parentNode !== parent) parent.insertBefore($('local-service'),parent.querySelector('.notice'));
}

function resourceBytes(value) {
    if (!Number.isFinite(value) || value < 0) return '未知';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
    return resourceNumber.format(value) + ' ' + units[unit];
}

function availableSpaceText(value, estimated) {
    if (!Number.isFinite(value)) return '可用容量未知';
    return (estimated ? '约 ' : '') + resourceBytes(value) + ' 可用';
}

function resourcePercent(value) {
    return Number.isFinite(value) && value >= 0 && value <= 100 ? Math.round(value) + '%' : '未知';
}

function staleResource(sample) {
    return !Number.isFinite(sample?.sampled_at) || Math.abs(Date.now() / 1000 - sample.sampled_at) > 60;
}

function resourceRows() {
    const local = snapshot.local_resources;
    const rows = [{id:LOCAL, name:snapshot.local.name || '本机', sample:local, stale:staleResource(local),
        online:true, label:'本机', tone:'good', platform:snapshot.local.platform, manageable:true}];
    const peers = new Map(snapshot.peers.map(peer => [peer.endpoint, peer]));
    const connected = new Set((snapshot.storage_devices || []).filter(d => d.connection).map(d => d.id));
    for (const device of devices.values()) {
        if (device.local || device.id === (snapshot.directory_self || snapshot.local.endpoint)) continue;
        const peer = peers.get(device.id);
        const sample = peer?.result?.resources || peer?.last_resources;
        const sampled = Boolean(peer && fresh(peer) && peer.result?.node);
        const online = sampled || Boolean(confirmed(peer));
        const state = peer ? peerState(peer) : {label:'待授权', tone:'warn'};
        const routeType = sampled ? peer.result.route : null;
        const platform = peer?.result?.node?.platform || peer?.last_node?.platform || device.platform;
        rows.push({id:device.id, name:device.name, sample, stale:!sampled || !peer.result.resources || staleResource(sample),
            online, route:routeType, label:online && routeType ? route(routeType) : state.label, tone:routeType === 'relay' ? 'warn' : state.tone,
            platform, phone:isPhone(peer, device),
            offline:state.tone === 'error', issue:online ? state.hint : peer?.error || peer?.result?.message || state.hint,
            manageable:connected.has('peer/' + device.id) && (peer?.result?.node || peer?.last_node)?.capabilities?.includes('node.management.v1')});
    }
    return rows;
}

function el(tag, cls, ...children) {
    const n = create(tag, '', cls);
    n.append(...children.filter(x=>x!=null));
    return n;
}
function txt(value, cls='') {return create('span', String(value), cls);}
function small(value, cls='') {return create('small', String(value), cls);}
function bar(used,total,label='占用率',tone=''){
    if(!Number.isFinite(used)||!Number.isFinite(total)||total<=0||used<0) return el('div','usage-bar unknown');
    const ratio=Math.max(0,Math.min(100,used/total*100));
    const b=el('div','usage-bar '+(tone||(ratio>=90?'near-limit':'')));
    const fill=el('span','usage-fill');fill.style.width=ratio+'%';b.append(fill);
    b.setAttribute('role','progressbar');b.setAttribute('aria-label',label);b.setAttribute('aria-valuenow',String(Math.round(ratio)));b.setAttribute('aria-valuemin','0');b.setAttribute('aria-valuemax','100');
    return b;
}
function statusText(label,tone='none'){const a=el('span','badge',label);a.dataset.tone=tone;return a;}
function amountPair(value,total){return resourceBytes(value)+' / '+resourceBytes(total);}
function memoryDetail(memory){
    if (!Number.isFinite(memory?.available)) return '未上报';
    if (Number.isFinite(memory?.free) && Number.isFinite(memory?.reclaimable) &&
        memory.free>=0 && memory.reclaimable>=0 && memory.free+memory.reclaimable===memory.available)
        return '空闲 '+resourceBytes(memory.free)+' · 预计可回收 '+resourceBytes(memory.reclaimable);
    return '可用量含系统估计可回收内存';
}
function validPct(used,total){return Number.isFinite(used)&&Number.isFinite(total)&&total>0?resourcePercent(used/total*100):'未知';}
function rowCell(value,cls=''){return el('td',cls,value);}
function makeTable(headers,rows,cls='data-table'){
    return el('table',cls,el('thead','',el('tr','',...headers.map(h=>el('th','',h)))),el('tbody','',...rows));
}
function summaryItem(label,value,detail,tone=''){
    return el('div','summary-item',small(label),el('strong','summary-value '+tone,value),small(detail));
}
function openDeviceStorage(id,path,connection,nativePath=false){
    const source=id===LOCAL?'local':'peer/'+id;
    activate(STORAGE);
    storageView.openLocation(source,path,connection,nativePath);
}
function metricCard(label,main,detail,used,total){
    return el('div','metric-card panel',small(label),el('strong','metric-main',main),bar(used,total,label),el('p','metric-sub quiet',detail));
}
function renderResources() {
    const selected = layout.selected;
    const isLocal = selected === LOCAL;
    const peer = isLocal ? null : findPeer(selected);
    const s = isLocal ? snapshot.local_resources : peer?.result?.resources || peer?.last_resources;
    const stale = staleResource(s) || (!isLocal && !(peer?.result?.resources && fresh(peer)));
    const sampling = isLocal || Boolean(peer && fresh(peer) && peer.result?.node);
    $('device-sample-time').textContent = Number.isFinite(s?.sampled_at)
        ? (stale ? '上次采样 · ' : '最近采样 · ') + new Date(s.sampled_at * 1000).toLocaleTimeString() : '等待采样';
    const source = (snapshot.storage_devices || []).find(d => d.id === (isLocal ? LOCAL : 'peer/' + selected));
    const canBrowse = layout.selected === LOCAL || Boolean(source?.connection);
    $('device-open-storage').disabled = !canBrowse;
    updateList('resource-detail', [selected, sampling, s?.cpu, s?.memory, s?.gpus], () => {
        if (!s) {
            if (!sampling) return [el('div','panel missing-info','等待设备连接并采样。')];
            return ['处理器','可用内存','可用显存'].map(label => el('div','metric-card panel',small(label),
                el('div','metric-skeleton'),small('等待节点采样')));
        }
        const items = [
            metricCard('处理器 · ' + (s.cpu?.logical ?? '未知') + ' 逻辑核', resourcePercent(s.cpu?.percent),
                s.cpu?.model || '型号未知', s.cpu?.percent, 100),
            metricCard('可用内存 · 共 ' + resourceBytes(s.memory?.total), resourceBytes(s.memory?.available),
                memoryDetail(s.memory), s.memory?.used, s.memory?.total)
        ];
        for (const gpu of s.gpus || []) {
            items.push(metricCard('可用显存 · ' + gpu.name, resourceBytes(gpu.memory?.available),
                '已用 ' + amountPair(gpu.memory?.used, gpu.memory?.total) + ' · GPU ' + resourcePercent(gpu.percent),
                gpu.memory?.used, gpu.memory?.total));
        }
        if (!s.gpus?.length) items.push(metricCard('可用显存', '未上报', '未取得独立显卡采样', null, null));
        return items;
    });
    $('device-volume-count').textContent = String(s?.disks?.length || 0);
    updateList('device-disks', [layout.selected, source?.connection, s?.disks], () => {
        if (!s?.disks?.length) return [el('p','missing-info quiet','未取得磁盘信息。')];
        const rows = s.disks.map(d => {
            const browse = button(source?.object_storage ? '授权目录' : '浏览',
                () => openDeviceStorage(selected, source?.object_storage ? undefined : d.path, source?.connection), 'text-button');
            browse.disabled = !canBrowse;
            return el('tr','', rowCell(el('div','volume-title', el('strong','',d.path), small(d.name === d.path ? '' : d.name || ''))),
                rowCell(d.filesystem || '未上报'), rowCell(amountPair(d.available, d.total)),
                rowCell(el('div','table-meter',bar(d.used,d.total,'磁盘占用'),small(validPct(d.used,d.total)))), rowCell(browse));
        });
        return [makeTable(['挂载卷','文件系统','可用 / 总量','使用率','操作'],rows,'data-table disk-table')];
    });
}
let cloudData = null, cloudRequest = null, cloudSelected = '', cloudFetched = 0, cloudEditing = null;
let cloudCapacityLoading = false, cloudCapacityRefresh = false, cloudError = '';
const cloudCapacities = new Map();
const cloudPartStamps = new WeakMap();
function updateCloudPart(root, values, build) {
    const stamp = JSON.stringify(values);
    if (cloudPartStamps.get(root) === stamp) return;
    root.replaceChildren(...build());
    cloudPartStamps.set(root, stamp);
}
function cloudUsage(c,d,period){const day=period==='day';return {used:day?c.usage[d].today:c.usage[d].bytes,limit:c.policy[d+(day?'_day_limit':'_limit')],remaining:day?c.usage[d].day_remaining:c.usage[d].remaining};}
function quotaPressure(c){return ['upload','download'].some(d=>['day','month'].some(p=>{const x=cloudUsage(c,d,p);return x.limit!=null&&(x.limit===0||x.used/x.limit>=.9);}));}
function quotaCell(c,d,p,compact=false){
    const v=cloudUsage(c,d,p), limited=v.limit!=null, exhausted=limited&&v.remaining===0,near=limited&&(exhausted||v.used/v.limit>=.9);
    const root=el('div','quota-cell',el('div','quota-value',el('strong','',resourceBytes(v.used)),small(limited?'/ '+resourceBytes(v.limit):'/ 不限')));
    if(limited)root.append(bar(v.used,v.limit,`${p==='day'?'今日':'本月'}${d==='upload'?'上传':'下载'}额度`,near?'near-limit':''),small((exhausted?'已用完':'剩 '+resourceBytes(v.remaining)),near?'limit-text':''));
    else root.append(small('未设置额度'));
    return root;
}
function capacityCell(q, warning, stale){
    const available = availableSpaceText(q?.free, q?.free_estimated);
    const hasTotal = Number.isFinite(q?.total);
    const root = el('div', 'capacity-cell');
    if (hasTotal) {
        root.append(el('div', 'quota-value', el('strong', '', available), small('/ ' + resourceBytes(q.total))),
            bar(q.used, q.total, '云盘容量'));
    } else {
        root.append(el('strong', '', available));
    }
    const hasUsage = hasTotal || Number.isFinite(q?.used);
    root.append(small(hasUsage ? '已用 ' + resourceBytes(q.used) : (warning || '服务商未提供'), !hasUsage && warning ? 'limit-text' : ''));
    if (hasUsage && warning) root.append(small(warning, 'limit-text'));
    if (stale) root.append(small('上次采样'));
    return root;
}
function cloudName(c){
    return el('div','cloud-name',el('strong','',cloudLabel(c)),small(c.stale?'所属节点离线 / 上次统计':quotaPressure(c)?'额度接近上限':c.usage.upload.running||c.usage.download.running?'传输中':'Rclone 远端',quotaPressure(c)?'limit-text':''));
}
function publishCloud() {
    if (!cloudData) return;
    cloudData.remotes = cloudData.remotes.map(remote => {
        const cached = cloudCapacities.get(remote.name);
        const capacity = cached?.value;
        return {...remote, quota: capacity?.quota || {}, capacity_warning: capacity?.warning,
            capacity_sampled_at: capacity?.sampled_at,
            capacity_stale: Boolean(capacity?.sampled_at && Object.keys(capacity.quota || {}).length &&
                (remote.stale || capacity.stale || Date.now() >= cached.expires))};
    });
    storageView.setCloudRows(cloudData.remotes);
    if (layout.active === CLOUD) drawCloud();
    if (layout.active === OVERVIEW) drawOverviewClouds();
}

async function refreshCloudCapacities(force = false) {
    if (cloudCapacityLoading) { cloudCapacityRefresh ||= force; return; }
    if (!cloudData) return;
    const names = cloudData.remotes.filter(row=>!row.stale).map(row => row.name).filter(name =>
        force || !cloudCapacities.has(name) || Date.now() >= cloudCapacities.get(name).expires);
    if (!names.length) return;
    cloudCapacityLoading = true;
    const worker = async () => {
        while (names.length) {
            const name = names.shift();
            const selected=cloudData.remotes.find(row => row.name === name && !row.stale);
            if (!selected) continue;
            let value;
            try {
                value = await api({action: 'storage-cloud-capacity', remote: name, connection:selected.connection, refresh: force});
            } catch (error) {
                value = {...cloudCapacities.get(name)?.value, warning: error.message, stale: true};
            }
            if (!cloudData.remotes.some(row => row.name === name && row.connection === selected.connection && !row.stale)) continue;
            cloudCapacities.set(name, {value, expires: Date.now() + (value.warning ? 30000 : 120000),
                receivedAt: performance.now()});
            publishCloud();
        }
    };
    try { await Promise.all([worker(), worker()]); }
    finally {
        cloudCapacityLoading = false;
        if (cloudCapacityRefresh) {
            cloudCapacityRefresh = false;
            refreshCloudCapacities(true);
        }
    }
}

function refreshCloud(force = false) {
    if (!snapshot) return Promise.resolve();
    if (cloudRequest) return force ? cloudRequest.then(() => refreshCloud(true)) : cloudRequest;
    if (!force && cloudFetched && Date.now() - cloudFetched < (cloudData?.remotes.some(c =>
        c.usage.upload.running || c.usage.download.running) ? 3000 : 12000)) return Promise.resolve();
    $('cloud-refresh').disabled = true;
    cloudRequest = (async () => {
        try {
            const startedAt = performance.now();
            const data = await api({action: 'storage-cloud-summary', refresh: force});
            if (!Array.isArray(data.remotes)) throw new Error('云盘统计响应无效。');
            cloudData = data;
            const names = new Set(data.remotes.map(row => row.name));
            for (const name of cloudCapacities.keys()) if (!names.has(name)) cloudCapacities.delete(name);
            if (data.capacities) {
                for (const name of names) {
                    if (cloudCapacities.get(name)?.receivedAt > startedAt) continue;
                    const sample = Object.hasOwn(data.capacities, name) && data.capacities[name];
                    if (sample && Number.isFinite(sample.ttl_ms)) {
                        cloudCapacities.set(name, {value: sample.value, expires: Date.now() + sample.ttl_ms,
                            receivedAt: startedAt});
                    } else {
                        cloudCapacities.delete(name);
                    }
                }
            }
            if (!names.has(cloudSelected)) cloudSelected = data.remotes[0]?.name || '';
            cloudError = '';
            publishCloud();
            refreshCloudCapacities(force);
        } catch (error) {
            cloudError = error.message;
            if (layout.active === OVERVIEW) drawOverviewClouds();
            if (layout.active === CLOUD) drawCloud();
        } finally {
            cloudFetched = Date.now();
            cloudRequest = null;
            $('cloud-refresh').disabled = false;
        }
    })();
    return cloudRequest;
}
function sumReported(values) {
    const known = values.filter(Number.isFinite);
    return known.length ? known.reduce((a, b) => a + b, 0) : null;
}
let overviewFallbackJobs = null;
function transferSummary() {
    const jobs = panelLive ? snapshot.storage_status?.jobs : overviewFallbackJobs;
    if (!Array.isArray(jobs)) return ['— / 2', '等待传输状态'];
    const running = jobs.filter(job => job.phase === 'running');
    const local=running.filter(job=>!job.owner_device);
    const remote=running.length-local.length;
    const speed = local.length && local.every(job => Number.isFinite(job.speed)&&job.lifecycle!=='unknown')
        ? speedText(local.reduce((total, job) => total + job.speed, 0)) : '';
    return [local.length + ' / 2', [speed || (local.length ? '本机传输进行中' : '本机传输槽位空闲'),
        remote?'远端任务 '+remote+' 项':''].filter(Boolean).join(' · ')];
}

function drawOverviewTransfers() {
    const values = transferSummary();
    updateList('overview-transfers', values, () => [small('本机传输槽位'), el('strong','summary-value',values[0]), small(values[1])]);
}

const overviewRows = new Map();
function drawOverviewDevices(rows) {
    updateList('overview-devices', rows.map(row => row.id), () => {
        overviewRows.clear();
        return [makeTable(['设备','CPU 负载','可用内存 / 总量','显卡 / 可用显存','主磁盘可用 / 总量','操作'], rows.map(row => {
            const cells = Array.from({length:6}, () => rowCell(''));
            const element = el('tr','',...cells);
            overviewRows.set(row.id, {element, cells, stamps:[]});
            return element;
        }), 'data-table overview-table')];
    });
    for (const row of rows) {
        const view = overviewRows.get(row.id), s = row.sample;
        const update = (index, value, build) => {
            const stamp = JSON.stringify(value);
            if (Object.hasOwn(view.stamps, index) && view.stamps[index] === stamp) return;
            view.cells[index].replaceChildren(build());
            view.stamps[index] = stamp;
        };
        update(0, [row.name,row.label,row.tone,s?.os,row.platform], () =>
            el('div','overview-device',button(row.name,() => selectDevice(row.id),'text-button node-name'),
                statusText(row.label,row.tone),small(s?.os || platform(row.platform) || '系统未知')));
        update(5, [row.offline,row.manageable,Boolean(operation)], () => {
            const action = row.offline ? button('探测',() => perform({action:'check',endpoint:row.id}), 'text-button')
                : row.manageable ? button('管理',() => nodeManagement.open(row.id),'text-button')
                : button('详情',() => selectDevice(row.id),'text-button');
            if (row.offline) action.disabled = Boolean(operation);
            return action;
        });
        const stale = !s || row.stale;
        view.element.className = stale ? 'stale-row' : '';
        view.cells[1].colSpan = stale ? 4 : 1;
        for (let index = 2; index <= 4; index++) view.cells[index].hidden = stale;
        if (stale) {
            update(1, ['stale',row.offline,row.online,row.platform,s?.sampled_at], () => {
                const stamp = Number.isFinite(s?.sampled_at) ? '上次采样 ' + new Date(s.sampled_at*1000).toLocaleString() + '。' : '';
                if (row.platform === 'android' && row.online) return stamp + '手机在线，资源快照可在手机设备页手动刷新。';
                return stamp + (row.offline ? '节点离线，恢复连接后自动刷新。' : '等待最新资源采样。');
            });
            continue;
        }
        update(1, s.cpu, () => el('div','overview-cpu',el('strong','',resourcePercent(s.cpu?.percent)),bar(s.cpu?.percent,100,'CPU 占用'),
            small([s.cpu?.logical && s.cpu.logical + ' 核',s.cpu?.model].filter(Boolean).join(' · ') || '型号未知')));
        update(2, s.memory, () => el('div','overview-ram',el('strong','',amountPair(s.memory?.available,s.memory?.total)),
            bar(s.memory?.used,s.memory?.total,'内存占用'),small(memoryDetail(s.memory))));
        update(3, s.gpus, () => el('div','overview-gpus',...(s.gpus?.length ? s.gpus.map(g => el('div','overview-gpu-row',
            el('strong','',amountPair(g.memory?.available,g.memory?.total)),bar(g.memory?.used,g.memory?.total,'显存占用'),small(g.name))) : [small('未上报')])));
        const disk = s.disks?.[0], mountPoints = (s.disks || []).map(d => d.path).join(' · ');
        update(4, [disk?.available,disk?.total,disk?.used,mountPoints], () => {
            const paths = small(mountPoints); paths.title = mountPoints;
            return disk ? el('div','overview-volume',el('strong','',amountPair(disk.available,disk.total)),bar(disk.used,disk.total,'磁盘占用'),paths) : small('未上报');
        });
    }
}

function renderOverview() {
    const rows = resourceRows();
    const ready = rows.filter(row => row.sample && !row.stale);
    const connected = rows.filter(row => row.online);
    const direct = connected.filter(row => row.route === 'direct').length;
    const relay = connected.filter(row => ['relay', 'member_relay'].includes(row.route)).length;
    const memory = sumReported(ready.map(row => row.sample.memory?.available));
    const total = sumReported(ready.map(row => row.sample.memory?.total));
    const gpus = ready.flatMap(row => row.sample.gpus || []);
    const vram = sumReported(gpus.map(gpu => gpu.memory?.available));
    const latest = Math.max(...ready.map(row => row.sample.sampled_at));
    $('overview-sampling').dataset.tone = ready.length ? 'good' : 'none';
    $('overview-sample-time').textContent = ready.length
        ? '自动采样 · ' + new Date(latest * 1000).toLocaleTimeString() : '等待最新采样';
    $('overview-count').textContent = String(rows.length);
    const metrics = [
        ['在线设备', connected.length + ' / ' + rows.length, '含本机 · ' + direct + ' 台直连 · ' + relay + ' 台中继'],
        ['可用内存', resourceBytes(memory), '已采样总容量 ' + resourceBytes(total)],
        ['空闲显存', resourceBytes(vram), gpus.length ? gpus.length + ' 块独立显卡' : '尚无独立显卡采样']
    ];
    for (const [i, data] of metrics.entries()) {
        updateList('overview-metric-' + i, data, () => [small(data[0]), el('strong','summary-value',data[1]), small(data[2])]);
    }
    drawOverviewTransfers();
    const pending = snapshot.mesh?.migration_errors || {};
    // Background Android probes often fail while asleep. Keep the row and
    // device diagnostics, and still surface explicit membership failures.
    const issues = rows.filter(row => pending[row.id] || (row.offline && !row.phone)).map(row => [
        row.name + (pending[row.id] ? ' · 旧配对迁入失败' : ' · 连接失败'),
        pending[row.id] || row.issue || '最近一次探测未响应。'
    ]);
    $('overview-warning').hidden = !issues.length;
    $('overview-reprobe').disabled = Boolean(operation);
    updateList('overview-issues', issues, () => issues.map(([title, detail]) => el('div','',el('strong','',title),el('p','quiet',detail))));
    drawOverviewDevices(rows);
    drawOverviewClouds();
    refreshCloud();
}

function drawOverviewClouds() {
    const rows = cloudData?.remotes;
    $('overview-cloud-count').textContent = rows ? String(rows.length) : '—';
    if (cloudError || !rows?.length) {
        updateList('overview-clouds', [cloudError, rows?.length], () => [el('p','missing-info quiet',
            cloudError || (rows ? (cloudData.warning || '织域未发现 Rclone 云盘。') : '正在读取云盘信息…'))]);
        return;
    }
    updateList('overview-clouds', rows, () => [makeTable(['云盘','可用空间','今日上传 / 限额','今日下载 / 限额','状态'], rows.map(c => {
        const warning = quotaPressure(c);
        const name = button(cloudLabel(c),() => {cloudSelected = c.name; activate(CLOUD);},'text-button node-name');
        return el('tr','',rowCell(el('div','cloud-name',name,small('Rclone · ' + c.policy.zone))),
            rowCell(capacityCell(c.quota,c.capacity_warning,c.capacity_stale)),rowCell(quotaCell(c,'upload','day')),
            rowCell(quotaCell(c,'download','day')), rowCell(statusText(c.stale?'上次统计':warning ? '接近上限' : c.capacity_warning ? '容量未确认' : '正常',c.stale||warning || c.capacity_warning ? 'warn' : 'good')));
    }), 'data-table overview-cloud-table')]);
}
function renderCloud() {
    drawCloud();
    refreshCloud();
}

function cloudPeriodCell(cloud, period) {
    const cell = el('div', 'quota-cell');
    for (const [direction, arrow] of [['upload', '↑'], ['download', '↓']]) {
        const {used, limit, remaining} = cloudUsage(cloud, direction, period);
        const near = limit != null && (limit === 0 || used / limit >= .9);
        const line = el('span', near ? 'limit-text' : '', arrow + ' ' + resourceBytes(used) + ' / ' + formatLimit(limit));
        line.title = (direction === 'upload' ? '上传' : '下载') + (limit == null ? '不限' : '剩余 ' + resourceBytes(remaining));
        cell.append(line);
    }
    return cell;
}

function drawCloud() {
    show('cloud-page-error', cloudError ? (cloudData ? '读取失败，显示上次结果：' : '') + cloudError : cloudData?.warning || '');
    if (!cloudData) {
        rendered.delete('cloud-table');
        $('cloud-table').replaceChildren(el('p', 'missing-info quiet', cloudError || '正在读取云盘…'));
        return;
    }
    const rows = cloudData.remotes;
    const today = dir => rows.reduce((sum, cloud) => sum + cloud.usage[dir].today, 0);
    const near = rows.filter(quotaPressure);
    $('cloud-count').textContent = String(rows.length);
    updateList('cloud-summary', rows, () => [
        summaryItem('已发现云盘', String(rows.length), '织域 Rclone 远端'),
        summaryItem('今日上传载荷', resourceBytes(today('upload')), '当前速率 ' + speedText(totalSpeed(rows, 'upload'))),
        summaryItem('今日下载载荷', resourceBytes(today('download')), '当前速率 ' + speedText(totalSpeed(rows, 'download'))),
        summaryItem('额度预警', near.length + ' 项', near.length ? '日 / 月额度已用达 90%' : '各盘额度正常', near.length ? 'limit-text' : '')
    ]);
    // Cloud identities and actions stay mounted while capacity and traffic change.
    updateList('cloud-table', rows.map(cloud => cloud.name), () => {
        if (!rows.length) return [el('p', 'missing-info quiet', '织域未发现 Rclone 云盘。')];
        const tableRows = rows.map(cloud => {
            const choose = button(cloudLabel(cloud), () => selectCloud(cloud.name), 'node-name text-button');
            const identity = el('div', 'cloud-name', choose, small('', 'cloud-state'));
            const actions = el('div', 'cloud-row-actions',
                button('设置限额', () => editCloudPolicy(cloud.name)),
                button('打开目录', () => openCloudStorage(cloud.name), 'text-button'));
            const row = el('tr', '', rowCell(identity), rowCell(), rowCell(), rowCell(), rowCell(), rowCell(actions));
            row.dataset.remote = cloud.name;
            row.addEventListener('click', event => {
                if (!event.target.closest('button')) selectCloud(cloud.name);
            });
            return row;
        });
        return [makeTable(['云盘名称', '容量使用', '今日上传 / 今日下载', '本月上传 / 本月下载', '重置周期', '操作'], tableRows, 'data-table cloud-table')];
    });
    const byName = new Map(rows.map(cloud => [cloud.name, cloud]));
    for (const row of $('cloud-table').querySelectorAll('tr[data-remote]')) {
        const cloud = byName.get(row.dataset.remote), warning = quotaPressure(cloud);
        const state = row.querySelector('.cloud-state');
        const label = cloud.stale?'所属节点离线 / 上次统计':warning ? '额度接近上限' : cloud.usage.upload.running || cloud.usage.download.running ? '传输中' : '已配置';
        if (state.textContent !== label) state.textContent = label;
        state.classList.toggle('limit-text', warning);
        updateCloudPart(row.children[1], [cloud.quota, cloud.capacity_warning, cloud.capacity_stale],
            () => [capacityCell(cloud.quota, cloud.capacity_warning, cloud.capacity_stale)]);
        for (const [index, period] of [[2, 'day'], [3, 'month']])
            updateCloudPart(row.children[index], ['upload', 'download'].map(direction => cloudUsage(cloud, direction, period)),
                () => [cloudPeriodCell(cloud, period)]);
        updateCloudPart(row.children[4], [cloud.policy.zone, cloud.policy.reset],
            () => [cloud.policy.zone + ' · ' + cloud.policy.reset]);
        const selected = String(row.dataset.remote === cloudSelected);
        row.dataset.selected = selected;
        row.querySelector('.node-name').setAttribute('aria-pressed', selected);
    }
    const current = rows.find(cloud => cloud.name === cloudSelected);
    updateList('cloud-details', current?.name || null, () => current ? [cloudDetail()] : []);
    if (current) updateCloudDetails($('cloud-details'), current);
}

function selectCloud(name) {
    if (name === cloudSelected) return;
    cloudSelected = name;
    drawCloud();
}

function openCloudStorage(name) {
    activate(STORAGE);
    const row=cloudData?.remotes.find(c=>c.name===name);
    storageView.openLocation(row?.source_id || 'remote/' + name, '', row?.connection);
}

function formatLimit(value, rate = false) { return value == null ? '不限' : resourceBytes(value) + (rate ? '/s' : ''); }
function cloudLabel(cloud) { return cloud.label || cloud.name; }
function speedText(value) { return Number.isFinite(value) ? resourceBytes(value) + '/s' : '未知'; }
function totalSpeed(rows, direction) {
    const speeds = rows.map(cloud => cloud.usage[direction].speed);
    return speeds.every(Number.isFinite) ? speeds.reduce((a, b) => a + b, 0) : null;
}

function cloudLimitContent(cloud) {
    const limitRows = ['upload', 'download'].map(direction => el('tr', '',
        rowCell(direction === 'upload' ? '上传' : '下载'), rowCell(quotaCell(cloud, direction, 'day')),
        rowCell(quotaCell(cloud, direction, 'month')), rowCell(el('div', 'quota-cell',
            el('strong', '', speedText(cloud.usage[direction].speed)), small('上限 ' + formatLimit(cloud.policy[direction + '_rate'], true))))));
    const content = [el('div', 'heading',
        el('h3', '', cloudLabel(cloud) + ' · 限额明细'), small(cloud.policy.zone + ' · ' + cloud.policy.reset)),
        makeTable(['方向', '日额度', '月额度', '当前 / 限速'], limitRows, 'data-table limits-table')];
    if (cloud.usage.upload.uncertain || cloud.usage.download.uncertain)
        content.push(el('p', 'reset-caption quiet', '统计含未完整记录的传输，额度为估计值。'));
    if (cloud.legacy_unallocated)
        content.push(el('p', 'reset-caption quiet', '旧记录缺少日期，未计入日额度。'));
    return content;
}

function updateCloudDetails(root, cloud) {
    updateCloudPart(root.querySelector('.cloud-limit-detail'), [cloud.policy, cloud.usage, cloud.legacy_unallocated],
        () => cloudLimitContent(cloud));
    const history = (cloud.history || []).slice(-7);
    const peak = Math.max(1, ...history.flatMap(day => [day.upload, day.download]));
    const chart = root.querySelector('.traffic-chart');
    chart.hidden = !history.length;
    updateCloudPart(chart, history, () => history.map(day => {
        const bars = el('div', 'traffic-bar-group');
        for (const [direction, label] of [['upload','上传'], ['download','下载']]) {
            const mark = el('div', 'traffic-bar ' + direction);
            mark.style.height = (day[direction] > 0 ? Math.max(1, day[direction] / peak * 100) : 0) + '%';
            mark.title = day.date + ' ' + label + ' ' + resourceBytes(day[direction]);
            bars.append(mark);
        }
        return el('div', 'traffic-day', bars, small(day.date));
    }));
    const disclosure = root.querySelector('.history-disclosure');
    disclosure.hidden = !history.length;
    root.querySelector('.history-empty').hidden = Boolean(history.length);
    const historyScroll = root.querySelector('.history-scroll');
    const scroll = historyScroll.scrollTop;
    updateCloudPart(historyScroll, history, () => [makeTable(['日期', '上传', '下载'],
        [...history].reverse().map(day => el('tr', '', rowCell(day.date), rowCell(resourceBytes(day.upload)), rowCell(resourceBytes(day.download)))),
        'data-table history-table')]);
    historyScroll.scrollTop = scroll;
}

function cloudDetail() {
    const limits = el('section', 'panel cloud-detail-card cloud-limit-detail');
    const trend = el('section', 'panel cloud-detail-card trend-card', el('div', 'heading', el('h3', '', '近 7 日流量'),
        el('span', 'chart-legend', el('i', 'legend-upload'), '上传', el('i', 'legend-download'), '下载')));
    trend.append(el('div', 'traffic-chart'),
        el('details', 'history-disclosure', el('summary', '', '每日明细'), el('div', 'history-scroll')),
        el('p', 'missing-info quiet history-empty', '暂无历史流量记录。'));
    return el('div', 'cloud-detail-grid', limits, trend);
}
function editCloudPolicy(name){
    const c=cloudData?.remotes.find(c=>c.name===name);if(!c)return;
    if(c.stale){WeviarUI.toast('云盘所属节点暂不可用，请刷新后重试。','warn');return;}
    cloudEditing={remote:name,connection:c.connection,saving:false};$('cloud-policy-title').textContent=cloudLabel(c)+' · 传输限制';$('cloud-policy-note').textContent=(c.owner_name||'当前节点')+' · 仅修改所属节点此云盘的传输限制；保存后用于新增任务。';
    const fields=el('div','policy-matrix');fields.append(el('div','policy-label'),el('strong','','上传'),el('strong','','下载'));
    for(const [suffix,label,factor] of [['_day_limit','日额度 (GiB)',2**30],['_limit','月额度 (GiB)',2**30],['_rate','限速 (MiB/s)',2**20]]){
        fields.append(el('span','policy-label',label));
        for(const d of ['upload','download']){const key=d+suffix,input=create('input');input.type='number';input.name=key;input.min='0';input.step='any';input.placeholder='不限';input.setAttribute('aria-label',(d==='upload'?'上传':'下载')+' '+label);input.value=c.policy[key]==null?'':String(c.policy[key]/factor);fields.append(input);}
    }
    $('cloud-policy-fields').replaceChildren(fields);$('cloud-reset-zone').value=c.policy.zone;$('cloud-reset-time').value=c.policy.reset;$('cloud-policy-error').textContent='';
    $('cloud-policy-form').querySelector('[type=submit]').disabled=false;$('cloud-policy-dialog').showModal();
}
async function saveCloudPolicy(event){
    event.preventDefault();
    const editing=cloudEditing;
    if(!editing||editing.saving)return;
    const form=$('cloud-policy-form'),policy={zone:$('cloud-reset-zone').value,reset:$('cloud-reset-time').value};
    for(const input of form.querySelectorAll('input[type=number]')){
        const factor=input.name.endsWith('_rate')?2**20:2**30;const value=input.value===''?null:Math.round(input.valueAsNumber*factor);
        if(value!==null&&(!Number.isSafeInteger(value)||value<(input.name.endsWith('_rate')?1:0))){$('cloud-policy-error').textContent='请输入有效的额度或正数限速，留空表示不限。';input.focus();return;}
        policy[input.name]=value;
    }
    const submit=form.querySelector('[type=submit]');submit.disabled=true;editing.saving=true;
    try{
        await api({action:'storage-cloud-policy',remote:editing.remote,connection:editing.connection,policy});
        if(cloudEditing===editing)$('cloud-policy-dialog').close();
        cloudFetched=0;await refreshCloud(true);
    }catch(e){
        if(cloudEditing===editing&&$('cloud-policy-dialog').open)$('cloud-policy-error').textContent=e.message;
        else WeviarUI.toast(editing.remote+' · '+e.message,'danger');
    }finally{editing.saving=false;if(cloudEditing===editing)submit.disabled=false;}
}

let androidControlPanel = null;
function openAndroidControl(peer, source) {
    if (!androidControlPanel) androidControlPanel = WeviarAndroidControl.create({
        call: (id, args) => api({action:'android-control',id,arguments:args})
    });
    androidControlPanel.open({device:peer.endpoint,connection:peer.connection,
        member:source?.member,incarnation:source?.incarnation,name:source?.name || peerName(peer)});
}

function phoneStamp(ms, current) {
    if (!Number.isFinite(ms) || ms <= 0) return '尚无采样时间';
    const date = new Date(ms);
    if (!Number.isFinite(date.getTime())) return '尚无采样时间';
    return current && Math.abs(Date.now() - ms) < 120000
        ? '最近采样 · ' + date.toLocaleTimeString() : '上次记录 · ' + date.toLocaleString();
}

function phoneStatusCards(node) {
    const {battery, screen, network} = node;
    const card = (icon, title, value, notes, meter) => el('div','metric-card panel',
        el('small','phone-label',consoleIcon(icon),title),el('strong','metric-main',value || '暂无数据'),
        meter, el('p','metric-sub quiet',notes.filter(Boolean).join(' · ')));
    const cards = [];
    if (battery && battery.supported !== false && battery.present !== false) {
        const pct = battery.percent;
        const known = Number.isFinite(pct) && pct >= 0 && pct <= 100;
        const charge = battery.charging === true ? (pct === 100 ? '已充满' : '充电中') :
            battery.charging === false ? '未充电' : '';
        cards.push(card('battery','电量',known ? resourcePercent(pct) : charge, [known && charge],
            known ? bar(pct,100,'剩余电量',battery.charging ? 'charging' : pct <= 20 ? 'near-limit' : 'normal') : null));
    }
    if (network && network.supported !== false) {
        const names = {wifi:'Wi-Fi',cellular:'移动数据',ethernet:'有线网络',vpn:'VPN',bluetooth:'蓝牙',usb:'USB'};
        const links = Array.isArray(network.transports) ? network.transports.filter(t => Object.hasOwn(names,t)).map(t => names[t]) : [];
        const offline = network.available === false;
        const status = network.blocked ? '访问受限' : network.suspended ? '网络已暂停' :
            network.validated === true ? '互联网已验证' : network.validated === false ? '互联网未验证' : '';
        cards.push(card('signal','手机网络',offline ? '未连接' : links.join(' + ') || (network.available ? '已连接' : ''),
            offline ? [] : [status,network.metered === true ? '按流量计费' : network.metered === false ? '不按流量计费' : '']));
    }
    if (screen && screen.supported !== false) {
        const display = ({1:'熄屏',2:'亮屏',3:'息屏显示',4:'息屏显示'})[screen.display_state] ||
            (screen.interactive === true ? '可交互' : screen.interactive === false ? '非交互' : '');
        const lock = screen.locked === true ? '已锁定' : screen.keyguard_showing === true ? '锁屏界面' :
            screen.locked === false ? '已解锁' : '';
        const {physical_width_px:w,physical_height_px:h} = screen;
        const resolution = [w,h].every(x => Number.isInteger(x) && x > 0) ? w + ' × ' + h : '';
        cards.push(card('phone','屏幕',display || lock,[display && lock,resolution]));
    }
    return cards.length ? cards : [el('p','panel missing-info','尚未收到手机状态，连接后可重新探测。')];
}

function renderPhone(peer, source) {
    const node = peer?.result?.node || peer?.last_node || {};
    const sample = peer?.result?.resources || peer?.last_resources;
    const current = Boolean(peer?.result?.node && fresh(peer));
    const device = node.device || {};
    const os = device.os_version ? 'Android ' + device.os_version : sample?.os || 'Android';
    $('device-platform').textContent = [device.manufacturer, device.model, os, device.api_level && 'API ' + device.api_level]
        .filter(Boolean).join(' · ');
    $('phone-status-time').textContent = phoneStamp(node.sampled_at_ms, current);
    $('phone-resource-time').textContent = phoneStamp(sample?.sampled_at * 1000, current && peer.result.resources);
    updateList('phone-status', [node.battery,node.screen,node.network], () => phoneStatusCards(node));
    const disk = sample?.disks?.find(d => d.scope === 'internal_data' || d.path === '/data');
    updateList('phone-capacity', [disk,sample?.memory], () => {
        const rows = [];
        for (const [title,info] of [['内部存储',disk],['运行内存',sample?.memory]]) {
            if (!Number.isFinite(info?.available)) continue;
            const total = info.total > 0 ? '共 ' + resourceBytes(info.total) : '';
            rows.push(metricCard(title + ' · 可用',resourceBytes(info.available),
                [Number.isFinite(info.used) && '已用 ' + resourceBytes(info.used),total].filter(Boolean).join(' · '),
                info.used,info.total));
        }
        return rows.length ? rows : [el('p','panel missing-info','尚无容量记录，可在手机的设备页刷新资源。')];
    });
    const storage = phoneStorage();
    $('phone-storage').disabled = !storage?.connection;
    $('phone-storage-note').textContent = storage?.connection
        ? '要共享更多文件夹，请在手机的「存储」页添加系统目录。'
        : '存储暂不可用，请确认手机已联网且本机已启用手机接入。';
    $('phone-control').hidden = !node.capabilities?.includes('android.screen.inspect');
    $('phone-control').disabled = Boolean(operation) || !peer?.connection || peer.result?.unavailable === 'local_native_disabled';
    $('phone-message').hidden = !source?.member || !source.incarnation || !node.capabilities?.includes('content.receive');
    const trace = peer?.last_native_attempt;
    const path = trace?.member_relay ? '成员中转' : ({direct:'直连',relay:'公共中继'})[trace?.route];
    const facts = [
        ['接入方式','Android 原生接入'],
        ['织域版本',node.version || device.version],
        ['上次连接路径',path],
        ['最近探测',peer?.last_checked && time(peer.last_checked)],
        ['最近连通',peer?.last_seen && time(peer.last_seen)],
        ['最近业务响应',confirmed(peer) && confirmed(peer) + ' · ' + time(peer.confirmed_at)],
        ['本机授权',source?.incarnation && (source.applied ? '已就绪' : '待应用')]
    ].filter(([,value]) => value);
    const details = [
        ['系统架构',sample?.arch],
        ['设备 ID',layout.selected,true],
        ['成员代次',source?.incarnation],
        ...nativeFacts(trace)
    ].filter(([,value]) => value);
    updateList('device-facts', facts, () => facts.map(fact));
    updateList('phone-details', details, () => details.map(fact));
}

function phoneStorage() {
    return snapshot.storage_devices?.find(d => d.id === 'peer/' + layout.selected && d.object_storage);
}

function renderDevice() {
    const peer = findPeer(layout.selected);
    const local = snapshot.local;
    const isLocal = layout.selected === LOCAL;
    const source = isLocal ? local : sharedDevice(layout.selected);
    const name = source?.name || (peer ? peerName(peer) : '本机');
    if (renderedDevice !== layout.selected) {
        renderedDevice = layout.selected;
        $('connection-details').open = true;
        $('phone-diagnostics').open = false;
    }
    $('device-title').textContent = name;
    $('device-crumb').textContent = name;
    const phone = !isLocal && isPhone(peer, source);
    const icon = phone ? 'phone' : 'computer';
    updateList('device-icon', icon, () => [consoleIcon(icon)]);
    $('computer-main').hidden = $('device-terminal').hidden = $('manage-device').hidden = phone;
    $('device-settings').hidden = phone || !isLocal;
    $('phone-main').hidden = $('phone-diagnostics').hidden = !phone;
    if (!phone) $('phone-control').hidden = $('phone-message').hidden = true;
    $('connection-details').hidden = !deviceDetails;
    $('device-detail-layout').classList.toggle('no-details', !deviceDetails);
    const state = isLocal ? {
        label: snapshot.busy ? '正在更新接入' : local.running ? '接入已启用' : '接入未启用',
        tone: local.running && !snapshot.busy ? 'good' : 'warn',
        hint: snapshot.message || (local.running ? '' : '可在本机连接设置中启用接入。')
    } : peer ? peerState(peer) : {
        label: '等待授权', tone: 'warn', hint: '本机正在同步成员访问配置。'
    };
    badge('device-status', state);
    show('device-message', state.hint);
    $('device-message').className = 'notice device-message' + (state.tone === 'error' ? ' error' : state.tone === 'warn' ? ' warn' : '');
    if (phone) return renderPhone(peer, source);
    const sample = isLocal ? snapshot.local_resources : peer?.result?.resources || peer?.last_resources;
    $('device-platform').textContent = [sample?.os || platform(source?.platform), sample?.arch, isLocal ? '本机回环' : route(peer?.result?.route)].filter(Boolean).join(' · ');
    const facts = isLocal ? [
        ['节点版本', local.version],
        ['连接路径', '本机回环'],
        ['接入状态', local.running ? '接入已启用' : '接入未启用'],
        ['SSH 端口', local.ssh_port == null ? '—' : String(local.ssh_port)],
        ['设备 ID', snapshot.directory_self || local.endpoint || '启用接入后显示', true]
    ] : peer ? peerFacts(peer) : [['设备 ID', layout.selected, true], ['成员状态', '正在同步访问配置']];
    const member = isLocal ? snapshot.mesh?.members?.find(m => m.local) : source;
    if (!isLocal) facts.push(['SSH 端口', peer?.result?.node?.ssh_port || '未上报']);
    if (member?.incarnation) facts.push(['成员代次', member.incarnation]);
    if (source?.incarnation) facts.push(['本机授权', source.applied === true ? '已就绪' : '待应用']);
    updateList('device-facts', facts, () => facts.map(fact));
    renderResources();

    const offers = Array.isArray(source?.capabilities) ? source.capabilities.filter(id => Object.hasOwn(capabilityNames, id)) : [];
    const nativeConsole = source?.capabilities?.includes('agent.claude-code.console');
    const consoleAvailable = nativeConsole;
    const nativeHistory = source?.capabilities?.includes('agent.claude-code.history');
    if (consoleAvailable && !offers.includes('agent.claude-code')) offers.push('agent.claude-code');
    const sessions = source?.capabilities?.includes('terminal.sessions');
    const codexDelegate = source?.capabilities?.includes('agent.codex.delegate');
    const canOperate = isLocal || Boolean(peer);
    const storage = snapshot.storage_devices?.find(d => d.id === (isLocal ? LOCAL : 'peer/' + layout.selected));
    $('manage-device').disabled = !isLocal && !(storage?.connection &&
        (peer?.result?.node || peer?.last_node)?.capabilities?.includes('node.management.v1'));
    const canBrowse = isLocal || Boolean(storage?.connection);
    $('device-terminal').disabled = Boolean(operation) || !(peer || (isLocal && sessions));
    const ssh = source?.capabilities?.includes('terminal.ssh');
    updateList('capabilities', [layout.selected, peer?.connection, name, offers, nativeConsole, nativeHistory, sessions, codexDelegate, canOperate, ssh, canBrowse, storage?.connection, Boolean(operation)], () => {
        const rows = [];
        if (sessions) {
            const manage = canOperate ? button('管理会话', () => openTab('sessions', peer || {endpoint: LOCAL, name})) : null;
            rows.push(capability('持久终端', '新建或接回本设备上的持久会话。', manage));
        }
        if (peer) {
            const open = button('打开终端', () => openTerminal(peer));
            open.disabled = Boolean(operation);
            rows.push(capability('SSH 终端', '在本机打开系统终端，命令在 ' + name + ' 上运行。', open));
        } else if (ssh) {
            rows.push(capability('SSH 终端', '允许已授权的设备连接。'));
        }
        if (canBrowse) rows.push(capability('跨设备存储', '浏览目录，跨节点复制文件。', button('浏览', () => openDeviceStorage(layout.selected, undefined, storage?.connection))));
        for (const id of offers) {
            if (id === 'agent.claude-code' && consoleAvailable) {
                const detail = '使用 ' + name + ' 上的项目目录和 Claude Code 历史。';
                rows.push(capability('Claude Code', detail, canOperate ? button('查看会话',()=>{preferredAgent='claude';activate(AGENTS);}) : null));
            } else if (id === 'agent.codex' && codexDelegate) {
                rows.push(capability('Codex', '检索原生对话、继续会话或派发任务。', button('查看会话', () => {preferredAgent='codex';activate(AGENTS);})));
            } else {
                rows.push(capability(capabilityNames[id], '由 ' + name + ' 提供。'));
            }
        }
        $('capability-count').textContent = rows.filter(row => row.className === 'capability').length + ' 项';
        return rows.length ? rows : [create('p', '暂无可用能力', 'quiet')];
    });
}

function renderSettings() {
    const local = snapshot.local;
    renderSettingNavigation();
    renderUpdates();
    const sshEnabled = local.ssh_enabled ?? local.running;
    $('settings-status').hidden = settingCategory !== 'ssh';
    badge('settings-status', {label: sshEnabled ? 'SSH 已启用' : 'SSH 已暂停', tone: sshEnabled ? 'good' : 'none'});
    const localId = snapshot.directory_self || local.endpoint || '';
    $('local-device-id').textContent = localId || '启用接入后显示';
    $('copy-local-id').disabled = !localId;
    $('exit-node').hidden = $('local-service').hidden = snapshot.can_exit !== true;
    $('exit-node').disabled = $('exit-node-service').disabled = Boolean(operation);
    const name = $('node-name');
    if (name.dataset.saved !== (snapshot.custom_name || '')) {
        name.dataset.saved = snapshot.custom_name || '';
        name.value = name.dataset.saved;
    }
    if (portValue !== local.ssh_port && document.activeElement !== $('local-port')) {
        portValue = local.ssh_port;
        $('local-port').value = portValue || 22;
    }
    $('local-connection-status').textContent = snapshot.message || (sshEnabled ? 'SSH 已启用' : 'SSH 已暂停');
    $('enable').hidden = Boolean(sshEnabled);
    $('disable').hidden = !sshEnabled;
    $('enable').disabled = snapshot.busy || sshEnabled || !!operation;
    $('disable').disabled = snapshot.busy || !sshEnabled || !!operation;
    $('local-port').disabled = snapshot.busy || sshEnabled;
    for (const id of ['save-name', 'agent-settings', 'detect-claude']) $(id).disabled = !!operation;
    $('mcp-address').value = location.origin + '/mcp';
    const skills = (snapshot.agent_skills || []).map(id => capabilityNames['agent.' + id]).filter(Boolean);
    $('agent-skill-status').textContent = skills.length ? '已安装到 ' + skills.join('、') : '未安装';
    $('claude-discovery-status').textContent = snapshot.claude_discovery?.label || '尚未报告检测状态';
    $('claude-discovery-message').textContent = snapshot.claude_discovery?.message || '';
    $('claude-sdk-missing').hidden = snapshot.claude_discovery?.sdk?.installable !== true;
    const consoleAvailable = canOpenClaude(null, true);
    $('settings-claude-console-note').textContent = consoleAvailable ? '打开独立的 Claude Code 节点控制台。'
        : '当前设备尚未公布 Claude Code 控制台能力，请检查 CLI 和登录状态后重新检测。';
    updateList('settings-claude-action', [consoleAvailable, local.name, Boolean(operation)], () => {
        const open = claudeLink(null, true);
        open.disabled = !consoleAvailable || Boolean(operation);
        return [decorateButton(open, 'external')];
    });
    renderMembers();
}

async function retireMember(member, conflict = false) {
    if (!member?.incarnation || operation) return;
    const name = (member.name || member.endpoint) + (conflict ? '（入域 ' + member.incarnation + '，签名身份 ' + member.member + '）' : '');
    const domain = snapshot.mesh?.domain;
    if (!await WeviarUI.confirm({title: '退役成员', description: '从当前织域退役 ' + name + '？',
        impact: '其他成员将同步撤销本次入域的访问授权。', confirmLabel: '退役成员'}) || snapshot.mesh?.domain !== domain) return;
    return perform({action: 'mesh-retire', endpoint: member.endpoint, incarnation: member.incarnation, member: member.member}, () => {
        if (layout.selected === member.endpoint) {
            layout.selected = LOCAL;
            saveLayout();
        }
        show('operation-message', '已提交成员退役，离线设备将在恢复连接后同步。');
    });
}

function memberProjectSync(state) {
    const labels = {pending: '项目待同步', in_flight: '项目同步中', applied: '项目已同步',
        not_confirmed: '项目同步尚未确认', error: '项目同步失败'};
    if (!state || typeof labels[state.phase] !== 'string') return '';
    let text = state.phase === 'applied' && state.dirty ? labels.pending : labels[state.phase];
    if (state.phase === 'error' || state.phase === 'not_confirmed') {
        if (state.error) text += ' · ' + state.error;
        if (Number.isSafeInteger(state.retry_seconds) && state.retry_seconds > 0)
            text += ' · ' + state.retry_seconds + ' 秒后重试';
    }
    return text;
}

function localNativeMember(mesh = snapshot?.mesh) {
    return mesh?.members?.find(member => member.local === true);
}

function canEnableNative(mesh = snapshot?.mesh) {
    return Boolean(mesh?.domain && !mesh.conflicted && !mesh.unavailable && !operation
        && localNativeMember(mesh)?.native === false);
}

async function enableNativeMember() {
    if (!canEnableNative()) return;
    const domain = snapshot.mesh.domain;
    const member = localNativeMember();
    if (!await WeviarUI.confirm({title: '启用手机接入', description: '在当前织域中启用本机与 Android 手机的原生通信？',
        impact: '本机成员资料将升级为 v2，保留原成员身份。请先将参与同步的桌面节点及 Windows SSH 授权助手更新到支持手机接入的版本。',
        confirmLabel: '启用手机接入'})) return;
    const current = localNativeMember();
    if (!canEnableNative() || snapshot.mesh.domain !== domain
        || ['endpoint', 'member', 'incarnation'].some(key => current?.[key] !== member[key])) return;
    return perform({action:'mesh-native-enable'}, () => {
        const enabled = snapshot.mesh?.domain === domain && localNativeMember()?.native === true;
        show('operation-message', enabled ? '本机已启用手机接入，可以接纳手机生成的申请码。'
            : '启用请求已返回，请刷新并核对本机手机接入状态。');
    });
}

function renderMembers() {
    const mesh = snapshot.mesh || {};
    const joined = Boolean(mesh.domain);
    const locked = !snapshot.mesh || Boolean(mesh.conflicted || mesh.unavailable) || Boolean(operation);
    $('mesh-domain').textContent = mesh.unavailable ? '本机名册不可用，织域访问已暂停。' : mesh.conflicted ? '本机入域身份冲突，访问已暂停。请在有效成员上处理冲突。' : joined ? '织域 ID · ' + mesh.domain : mesh.left ? '本机已退出织域' : '本机尚未加入织域';
    show('mesh-error', mesh.error || '');
    $('mesh-admin').hidden = !mesh.requires_shared_admin;
    $('mesh-admin').disabled = locked;
    $('mesh-enroll').hidden = joined || Boolean(mesh.conflicted || mesh.unavailable);
    $('mesh-accept-form').hidden = $('mesh-leave').hidden = !joined || Boolean(mesh.conflicted || mesh.unavailable);
    for (const id of ['mesh-create','mesh-request','mesh-leave']) $(id).disabled = locked;
    $('mesh-accept').disabled = locked || !previewApplication();
    const native = localNativeMember(mesh)?.native;
    $('mesh-native-panel').hidden = !joined || Boolean(mesh.conflicted || mesh.unavailable);
    $('mesh-native-status').textContent = native === true ? '本机已启用手机接入。'
        : native === false ? '本机尚未启用手机接入。' : '尚未取得本机手机接入状态，请刷新或更新节点。';
    $('mesh-native-enable').hidden = native === true;
    $('mesh-native-enable').disabled = !canEnableNative(mesh);
    if (joined) {
        $('mesh-request-result').hidden = true;
        $('mesh-code').value = '';
    }
    const pending = mesh.migration_pending || [];
    show('mesh-pending', pending.length ? '等待自动迁入 · ' + pending.map(id => {
        const name = devices.get(id)?.name || id;
        const reason = mesh.migration_errors?.[id];
        return reason ? `${name}（${reason}）` : name;
    }).join('、') : '');
    const unsynced = mesh.pending_sync || [];
    show('mesh-propagation', unsynced.length ? (mesh.left ? '退出通知等待送达' : '成员变更等待同步') + ' · '
        + unsynced.map(id => devices.get(id)?.name || id).join('、') : '');
    const members = (mesh.members || []).map(member => {
        const local = member.local === true;
        const peer = findPeer(member.endpoint);
        const reachable = local ? '本机' : peer ? peerState(peer).label : '尚无连接采样';
        return {member, local, reachable, projectSync: local ? null : mesh.project_sync?.[member.endpoint],
            name: devices.get(member.endpoint)?.name || member.name || member.endpoint};
    });
    const conflicts = new Map((mesh.conflicts || []).map(member =>
        [member.member + '/' + member.incarnation, {member, conflict:true, local:member.local === true,
            name:member.name || member.endpoint}]));
    updateList('members', [members, [...conflicts.values()], locked], () => {
        if (!members.length && !conflicts.size) return [create('p', '暂无成员', 'quiet empty')];
        const table = create('div', '', 'member-table');
        const head = create('div', '', 'member-table-head');
        head.append(...['设备', 'SSH 账号', '本机授权 / 连接', '操作'].map(label => create('span', label)));
        table.append(head);
        for (const {member, local, reachable, projectSync, name, conflict} of [...members, ...conflicts.values()]) {
            const row = create('div', '', 'member-row');
            const identity = create('div', '', 'member-name');
            const label = create('div', '', 'member-name-text');
            label.append(create('strong', name));
            if (conflict) {
                label.append(small('入域 ' + member.incarnation), small('签名身份 ' + member.member));
            }
            identity.append(consoleIcon(!member.local && isPhone(findPeer(member.endpoint), member) ? 'phone' : 'computer'), label);
            identity.title = member.endpoint;
            const status = create('div', '', 'member-state');
            status.append(create('span', conflict ? '身份冲突' : local ? '本机' : member.applied === true ? '已就绪' : '待应用', 'badge'));
            if (conflict || !local) status.append(create('p', conflict ? '访问已暂停' : reachable, 'quiet'));
            const projectStatus = memberProjectSync(projectSync);
            if (projectStatus) status.append(create('p', projectStatus, 'quiet'));
            const actions = create('div', '', 'actions member-actions');
            if (!local) {
                if (!conflict) actions.append(button('查看设备', () => selectDevice(member.endpoint)));
                const retire = button('退役', () => retireMember(member, conflict), 'danger');
                retire.disabled = locked || !joined;
                actions.append(retire);
            }
            row.append(identity, create('span', member.ssh_user || '—', 'mono member-account'), status, actions);
            table.append(row);
        }
        return [table];
    });
}

function previewApplication() {
    const code = ($('mesh-application').value || '').trim();
    const prefix = 'wevia-join-v1.';
    let profile;
    if (code.startsWith(prefix) && code.length <= 65536) {
        try {
            const raw = atob(code.slice(prefix.length).replace(/-/g, '+').replace(/_/g, '/'));
            const data = JSON.parse(new TextDecoder().decode(Uint8Array.from(raw, c => c.charCodeAt(0))));
            if (endpointPattern.test(data.profile?.endpoint) && typeof data.profile.name === 'string') profile = data.profile;
        } catch { /* The backend verifies the complete signed application. */ }
    }
    $('mesh-preview').textContent = profile ? (profile.name || '新设备') + ' · ' + profile.endpoint
        : code ? '无法识别申请码，请从新设备重新复制。' : '';
    return profile;
}

function renderUpdates() {
    const {phase = 'idle', latest, message} = snapshot.update || {};
    const active = ['checking', 'downloading', 'switching'].includes(phase);
    $('wevia-installed-version').textContent = '已安装 ' + snapshot.local.version;
    $('wevia-update-status').textContent = message || ({
        idle: '从 GitHub Releases 检查此设备的节点更新。',
        checking: '正在检查最新版本…',
        up_to_date: '当前已是最新版本。',
        available: '可安装 ' + latest + '。更新时节点面板会短暂重连。',
        downloading: '正在下载并校验 ' + latest + '…',
        switching: '正在切换节点服务，面板会自动重新连接…',
        complete: '更新完成。',
        error: '更新未完成，可以重新检查。'
    }[phase] || '');
    $('wevia-update-check').disabled = !snapshot.update || active || !!operation;
    $('wevia-update-install').hidden = phase !== 'available';
    $('wevia-update-install').disabled = !!operation;
    const launcher = snapshot.launcher_update || {};
    const launcherMessage = {unregistered:'未登记原安装目录。旧版已迁入更新槽的设备可在此补充登记。',
        registered:'已登记，后续在线升级会更新实际启动器。', pending:'节点已切换，正在替换顶层启动器…',
        complete:'实际启动器已更新至当前版本。', error:'节点已切换，但启动器更新失败，可重试。'};
    $('launcher-status').textContent = (launcher.message || launcherMessage[launcher.phase] || '旧版节点不支持此状态。') + (launcher.path ? ' · ' + launcher.path : '');
    $('launcher-register').disabled = !snapshot.launcher_update || !!operation || active || launcher.phase === 'pending';
    $('launcher-refresh').disabled = !!operation || active || !['registered','error'].includes(launcher.phase);
    const startup = snapshot.autostart;
    if (startup) {
        const toggle = $('autostart-toggle');
        const enabled = startup.enabled === true;
        toggle.setAttribute('aria-checked', String(enabled));
        toggle.disabled = !!operation || active || launcher.phase === 'pending' || !!startup.error ||
            (!enabled && !!startup.message);
        $('autostart-state').textContent = operation === 'set-autostart' ? '正在保存…'
            : startup.error ? '状态未知' : enabled ? '已开启' : '已关闭';
        show('autostart-message', startup.error || startup.message);
    }
}

function showAgentDialog() {
    const offers = snapshot.local.capabilities || [];
    $('agent-kind').value = offers.includes('agent.claude-code') ? 'claude-code' : 'codex';
    $('agent-error').textContent = '';
    showAgentCommand('');
    $('agent-dialog').showModal();
}

function showAgentCommand(command) {
    $('agent-manual-command').value = command;
    $('agent-manual-command').hidden = $('agent-manual-label').hidden = !command;
}

$('agent-close').addEventListener('click', () => $('agent-dialog').close());
$('agent-form').addEventListener('submit', async event => {
    event.preventDefault();
    if (operation) return;
    const agent = $('agent-kind').value;
    $('agent-error').textContent = '';
    showAgentCommand('');
    $('agent-install').disabled = true;
    try {
        await perform({action: 'agent-install', agent}, result => {
            if (result.installed === false) {
                $('agent-error').textContent = result.message;
                showAgentCommand(result.command);
                return;
            }
            $('agent-dialog').close();
            show('operation-message', agent==='claude-code'?'Claude Code 的用户级 MCP 和 weviar Skill 已安装。':'Codex 的 weviar Skill 已安装。');
        }, message => { $('agent-error').textContent = message; });
    } finally {
        $('agent-install').disabled = false;
    }
});

function renderWork(tab) {
    if (tab.kind === 'sessions') {
        renderTerminalSessions(tab);
        return;
    }
    $('work-sessions').hidden = true;
    $('work-session-section').hidden = true;
    $('work-launch-card').hidden = false;
    const local = tab.endpoint === LOCAL;
    const peer = findPeer(tab.endpoint);
    const name = local ? snapshot.local.name || '本机' : peer ? peerName(peer) : tab.label || tab.endpoint.slice(0, 12);
    $('work-title').textContent = name + ' · ' + workKinds[tab.kind];
    $('work-crumb').textContent = name + ' › ' + workKinds[tab.kind];
    updateList('work-icon', tab.kind, () => [consoleIcon('terminal')]);
    $('work-platform').textContent = ['执行设备 ' + name, platform(local ? snapshot.local.platform : peer?.result?.node?.platform)].filter(Boolean).join(' · ');
    badge('work-status', local ? {label:'本机',tone:'good'} : peer ? peerState(peer) : {label: '设备不在列表', tone: 'warn'});
    const key = keyFor(tab);
    const session = terminalResults.get(key);
    let message = '已恢复工作区。重新打开时会新建一个 SSH 连接。';
    if (!peer && !local) message = '当前没有此设备的可用连接。请查看织域成员状态。';
    else if (session?.phase === 'opening') {
        message = '正在请求打开 ' + name + ' 的系统终端…';
    } else if (session?.phase === 'launched') {
        message = '已请求打开本机的系统终端。SSH 是否登录成功，请以终端窗口中的结果为准。';
    } else if (session?.phase === 'manual') {
        message = session.message || '当前环境无法打开窗口。请在本机终端运行下方命令。';
    } else if (session?.phase === 'failed') {
        message = '未能打开终端。' + session.message;
    }
    $('work-message').textContent = message;
    $('work-message').className = 'notice device-message' + (session?.phase === 'failed' ? ' error' : !peer && !local ? ' warn' : '');
    const command = peer ? session?.command || peer.result?.ssh_command || '' : '';
    $('work-command-panel').hidden = false;
    if ($('work-command').value !== command) $('work-command').value = command;
    $('copy-command').disabled = !command;
    $('work-command-note').textContent = command ? '无法自动打开窗口时，可在本机终端运行此命令。'
        : '尚未取得连接命令，请先探测连接或打开系统终端。';
    const executable = Boolean(peer);
    $('work-terminal-open').disabled = !executable || Boolean(operation);
    updateList('work-launch-icon', 'terminal', () => [consoleIcon('terminal')]);
    updateList('work-actions', [key, peer?.connection, executable, Boolean(operation), Boolean(command)], () => {
        const open = toolButton('打开系统终端', 'terminal', () => openTerminal(peer));
        const copy = toolButton('复制连接命令', 'copy', () => $('copy-command').click());
        open.disabled = !executable || Boolean(operation);
        copy.disabled = !command;
        return [open, copy];
    });
    const facts = peer ? peerFacts(peer, false) : [];
    updateList('work-facts', facts, () => facts.map(fact));
    document.querySelector('.work-connection').hidden = !facts.length;
}

function renderTerminalSessions(tab) {
    const local = tab.endpoint === LOCAL;
    const peer = findPeer(tab.endpoint);
    const device = local ? snapshot.local : peer?.result?.node;
    const supported = device?.capabilities?.includes('terminal.sessions');
    const key = keyFor(tab);
    const current = sessionPanels.get(key);
    const items = supported ? current?.items || [] : [];
    const listPhase = !supported ? 'unavailable' : current?.listLoading ? 'loading'
        : current?.listError ? 'error' : Array.isArray(current?.items) ? 'ready' : 'idle';
    if (!items.some(session => session.id === selectedSessions.get(key))) selectedSessions.delete(key);
    const selected = selectedSessions.get(key);
    const busy = Boolean(operation);
    $('work-title').textContent = `${local ? '本机' : peer ? peerName(peer) : tab.label} · 终端会话`;
    $('work-platform').textContent = ['执行设备', platform(device?.platform)].filter(Boolean).join(' · ');
    $('work-crumb').textContent = $('work-title').textContent;
    updateList('work-icon', 'sessions', () => [consoleIcon('terminal')]);
    badge('work-status', local ? {label: '本机', tone: 'good'} : peer ? peerState(peer) : {label: '设备不在列表', tone: 'warn'});
    $('work-message').textContent = supported
        ? current?.message || '关闭窗口或按 Ctrl+] 离开。再次接回会将控制切到新窗口。'
        : '此设备尚未公布终端会话服务。更新对端后重新探测。';
    $('work-message').className = 'notice device-message' + (listPhase === 'error' ? ' error' : listPhase === 'unavailable' ? ' warn' : '');
    $('work-launch-card').hidden = true;
    $('work-sessions').hidden = false;
    $('work-session-section').hidden = false;
    $('work-session-count').textContent = Array.isArray(current?.items) && supported ? items.length + ' 项' : '';
    $('work-command-panel').hidden = !supported || !current?.command;
    $('work-command').value = supported ? current?.command || '' : '';
    $('copy-command').disabled = !$('work-command').value;
    $('work-command-note').textContent = '无法自动打开窗口时，可在本机终端运行此命令。';
    document.querySelector('.work-connection').hidden = true;
    async function endSession(id) {
        const connection = findPeer(tab.endpoint)?.connection;
        if (await WeviarUI.confirm({title: '结束终端', description: '结束终端 ' + id.slice(0, 8) + '？',
            impact: '此终端内正在运行的程序会退出。', confirmLabel: '结束终端'}) && sessionPanels.get(key) === current) {
            changeTerminalSession(tab, 'close', id, undefined, connection);
        }
    }
    function selectSessionRow(id) {
        selectedSessions.set(key, id);
        renderTerminalSessions(tab);
    }
    updateList('work-actions', [key, Boolean(supported), busy, selected], () => {
        if (!supported) return [];
        const add = toolButton('新建终端','plus', () => newTerminalSession(tab));
        const refresh = toolButton('刷新列表','refresh', () => changeTerminalSession(tab, 'list'));
        const attach = toolButton('接回','terminal', () => { if (selected) changeTerminalSession(tab, 'attach', selected); });
        const close = toolButton('结束','stop', () => { if (selected) endSession(selected); }, 'danger');
        add.disabled = refresh.disabled = busy;
        attach.disabled = close.disabled = busy || !selected;
        return [add, refresh, create('span','','sep'), attach, close];
    });
    updateList('work-sessions', [key, items, listPhase, current?.listError, busy, selected], () => {
        const notices = [];
        if (listPhase === 'error') notices.push(create('p', '读取终端会话失败：' + current.listError
            + (items.length ? '。以下为上次读取结果，请刷新列表。' : '。请刷新列表重试。'), 'session-list-notice error'));
        else if (listPhase === 'loading') notices.push(create('p', '正在读取终端会话…', 'session-list-notice quiet'));
        if (!items.length) return notices.length ? notices : [create('p', {
            unavailable: '终端会话服务不可用。', ready: '暂无终端会话', idle: '尚未读取终端会话。'
        }[listPhase], 'quiet empty')];
        const table = create('div', '', 'session-table');
        const head = create('div', '', 'session-table-head');
        head.append(...['名称','状态','PID','操作'].map(label => create('span', label)));
        table.append(head);
        for (const session of items) {
            const row = create('div', '', 'session-row' + (session.id === selected ? ' selected' : ''));
            const name = toolButton('终端 ' + session.id.slice(0,8), 'terminal', () => selectSessionRow(session.id), 'session-name');
            name.title = session.id;
            if (session.wsl_distribution) {
                name.title = 'WSL · ' + session.wsl_distribution + ' · ' + session.id;
                name.append(create('span', ' · WSL ' + session.wsl_distribution));
            }
            name.setAttribute('aria-pressed', String(session.id === selected));
            const state = create('span', session.attached ? '已连接' : '可接回', 'badge');
            state.dataset.tone = session.attached ? 'good' : 'none';
            const actions = create('div','','actions session-actions');
            const attach = toolButton('接回','terminal', () => changeTerminalSession(tab,'attach',session.id), 'primary');
            const close = button('结束', () => endSession(session.id), 'danger');
            attach.disabled = close.disabled = busy;
            actions.append(attach, close);
            row.append(name, state, create('span', session.pid == null ? '—' : String(session.pid),'mono'), actions);
            row.addEventListener('click', event => { if (!event.target.closest('button')) selectSessionRow(session.id); });
            table.append(row);
        }
        return [...notices, table];
    });
    if (supported && !current && !busy && !choosingTerminal) queueMicrotask(() => {
        if (layout.active === key && !operation && !choosingTerminal && !sessionPanels.has(key)) changeTerminalSession(tab, 'list');
    });
}

async function newTerminalSession(tab, cwd, connection = findPeer(tab.endpoint)?.connection) {
    if (!supportsWslSelection(tab.endpoint)) return changeTerminalSession(tab, 'new', undefined, cwd, connection);
    const distribution = await chooseTerminal(tab.endpoint, connection, true);
    if (distribution === null) render();
    else changeTerminalSession(tab, 'new', undefined, cwd, connection, distribution || undefined);
}

function changeTerminalSession(tab, action, id, cwd, connection = findPeer(tab.endpoint)?.connection, wsl_distribution) {
    if (operation || exitStatus || !snapshot) return;
    const key = keyFor(tab);
    const state = sessionPanels.get(key) || {};
    if (action === 'list') {
        state.listLoading = true;
        state.listError = '';
    }
    state.message = {list: '正在获取终端会话…', new: '正在新建终端…', attach: '正在打开终端…', close: '正在结束终端…'}[action];
    state.command = '';
    sessionPanels.set(key, state);
    perform({action: `terminal-${action}`, endpoint: tab.endpoint, session_id: id, cwd, connection, wsl_distribution}, result => {
        if (sessionPanels.get(key) !== state) return;
        state.message = '';
        if (action === 'list') {
            state.listLoading = false;
            state.items = result.sessions;
        }
        if (action === 'new') {
            state.items = [result.session, ...(state.items || [])];
            queueMicrotask(() => {
                if (sessionPanels.get(key) !== state) return;
                if (connection !== findPeer(tab.endpoint)?.connection) {
                    state.message = '设备连接已变更，请重新选择要接回的会话。';
                    render();
                    return;
                }
                changeTerminalSession(tab, 'attach', result.session.id, undefined, connection);
            });
        }
        if (action === 'close') state.items = state.items.filter(session => session.id !== id);
        if (action === 'attach') {
            state.command = result.ssh_command || '';
            state.message = result.launched ? '已请求打开终端。连接状态以终端窗口和刷新后的列表为准。'
                : '请在本机终端运行下方命令接回会话。';
        }
    }, message => {
        if (sessionPanels.get(key) !== state) return;
        state.message = message;
        if (action === 'list') {
            state.listLoading = false;
            state.listError = message || '节点服务请求失败';
        }
    });
}

function renderConnection() {
    const name = snapshot?.local.name || (connectionError ? '本机未连接' : '正在连接…');
    if ($('current-device').textContent !== name) $('current-device').textContent = name;
    $('current-device').dataset.tone = connectionError ? 'error' : snapshot ? 'good' : 'none';
    $('summary').dataset.tone = connectionError ? 'error' : snapshot ? 'good' : 'none';
    let summary = connectionError ? '本机节点连接中断' : '正在读取节点…';
    if (!connectionError && snapshot) {
        const online = snapshot.peers.filter(peer => confirmed(peer) || (fresh(peer) && peer.result?.node)).length;
        summary = snapshot.mesh?.domain ? '已连接织域 · ' + (online + 1) + ' 台设备在线' : '本机在线 · 尚未加入织域';
    }
    if ($('summary').textContent !== summary) $('summary').textContent = summary;
    show('api-error', connectionError);
}

let messagePage;
// Read-only, scoped to this panel. Invalidation also fences in-flight reads.
function agentReadCache() {
    const values=new Map(), pending=new Map();
    let bytes=0;
    function clear() { values.clear(); pending.clear(); bytes=0; }
    function read(key, load, ttl=12000, force=false) {
        const old=values.get(key);
        if (!force && old?.expires>Date.now()) return Promise.resolve(old.value);
        if (!force && pending.has(key)) return pending.get(key);
        if (old) { bytes-=old.size; values.delete(key); }
        const result=Promise.resolve().then(load).then(value=>{
            if (pending.get(key)!==result) return value;
            const size=JSON.stringify(value).length*2;
            if (size<=1024*1024 && !value.pending?.length) {
                values.set(key,{value,size,expires:Date.now()+ttl});
                bytes+=size;
                while (bytes>4*1024*1024 || values.size>32) {
                    const first=values.keys().next().value;
                    bytes-=values.get(first).size;
                    values.delete(first);
                }
            }
            return value;
        }).finally(()=>{if (pending.get(key)===result) pending.delete(key);});
        pending.set(key,result);
        return result;
    }
    document.addEventListener('wevia-connections-invalidated',clear);
    return {read,clear};
}

function agentTarget(id) {
    const local=id===LOCAL, peer=local?null:findPeer(id);
    const member=local?localNativeMember():sharedDevice(id);
    const info=local?snapshot.local:peer?.result?.node||peer?.last_node;
    return {device:id,connection:peer?.connection,name:local?info.name:member?.name,
        account:local?info.ssh_account:peer?.ssh_user,
        identity:[snapshot.mesh?.domain,member?.member,member?.incarnation,local?snapshot.directory_self:null],
        caps:info?.capabilities||[],local};
}
const projectHistoryCache=agentReadCache();
function projectHistory(target,project_id,agent,force=false) {
    const {device:endpoint,connection,account,identity}=target;
    const params={project_id,agent};
    return projectHistoryCache.read(JSON.stringify([endpoint,connection,account,identity,params]),
        ()=>api({action:'node-manage',endpoint,connection,operation:'project-agent-sessions',params}),15000,force);
}

let agentPage, preferredAgent, openingProject;
function openProjectChat(target,provider,binding,session) {
    layout.selected=target.id;
    preferredAgent=provider;
    openingProject=true;
    try { activate(AGENTS); } finally { openingProject=false; }
    agentPage.openProject(target,provider,binding,session);
}
function messagesPage() {
    return messagePage ||= createMessages(api, folder => openDeviceStorage(LOCAL, folder, null, true));
}
function render() {
    if (exitStatus) {
        $('workspace-tabs').hidden = $('btn-open-cmd').hidden = true;
        $('current-device').dataset.tone = exitStatus === 'stopped' ? 'error' : 'warn';
        $('current-device').textContent = exitStatus === 'stopped' ? '本机已停止' : '本机正在停止';
        $('node-workspace').hidden = true;
        $('exit-view').hidden = false;
        show('exit-status', exitStatus === 'stopped' ? '本机服务已停止。重新打开 Weviar 即可启动。' : '正在停止本机服务…');
        return;
    }
    renderTabs();
    renderConnection();
    if (!snapshot) return;
    $('console-loading').hidden = true;
    const local = snapshot.local;
    if (!layout.selected || (layout.selected !== LOCAL && !sharedDevice(layout.selected))) layout.selected = LOCAL;
    renderSidebar();
    const tab = layout.tabs.find(item => keyFor(item) === layout.active);
    const storage = layout.active === STORAGE;
    const projects = layout.active === PROJECTS;
    const settings = layout.active === SETTINGS;
    const overview = layout.active === OVERVIEW, cloud = layout.active === CLOUD;
    const messages = layout.active === MESSAGES;
    const agents = layout.active === AGENTS;
    const full = overview || cloud || messages || agents;
    $('agents-view').hidden = !agents;
    if (agents && !agentPage) agentPage = createAgentPage(api, (id,task,notify) => nodeManagement.open(id,'tasks',task,notify),
        id=>{layout.selected=id; activate(AGENTS);});
    if (agents) {
        const localTarget = layout.selected === LOCAL;
        const peer = localTarget ? null : findPeer(layout.selected);
        const available=[[LOCAL,(local.name||'本机')+' · 本机'],...[...devices.values()]
            .filter(d=>d.id!==(snapshot.directory_self||local.endpoint) && (d.id===layout.selected || !isPhone(findPeer(d.id),d)))
            .map(d=>[d.id,d.name+(findPeer(d.id)?.connection?'':' · 未连接')])];
        agentPage.devices(available,layout.selected);
        agentPage.show(agentTarget(layout.selected), canOpenClaude(peer,localTarget) ? claudeLink(peer,localTarget,agentPage.claudeProject) : null, preferredAgent, openingProject);
        preferredAgent=undefined;
    } else agentPage?.hide();
    $('messages-view').hidden = $('messages-nav').hidden = $('messages-tools').hidden = !messages;
    if (typeof createMessages === 'function' && (messages || messagePage)) {
        messagesPage().visible(messages);
    }
    $('node-toolbar').hidden = storage || agents;
    $('workspace-content').hidden = storage;
    $('node-footer').hidden = false;
    $('device-tools').hidden = storage || projects || settings || full || !!tab;
    $('overview-tools').hidden = !overview;
    $('cloud-tools').hidden = !cloud;
    $('settings-tools').hidden = !settings;
    $('work-actions').hidden = !tab;
    $('devices').hidden = settings || projects || messages;
    $('project-tools').hidden = $('project-nav').hidden = $('project-view').hidden = !projects;
    $('settings-nav').hidden = !settings;
    $('workspace-content').className = 'workspace-content' + (agents ? ' agent-layout' : railClosed ? ' rail-closed' : '');
    if (settings) $('back-device').textContent='返回'+(pages.find(([id])=>id===fromSettings)?.[1] || '工作区');
    if (cloud) $('cloud-back-storage').textContent=fromCloud===OVERVIEW?'返回资源总览':'返回存储';
    $('workspace-content').querySelector?.('.sidebar')?.toggleAttribute('inert', railClosed);
    $('node-rail-toggle').setAttribute('aria-pressed', String(!railClosed));
    $('node-details-toggle').hidden = storage || projects || settings || full || !!tab;
    $('node-details-toggle').setAttribute('aria-pressed', String(deviceDetails));
    $('rail-note').textContent = settings ? '设置仅对当前节点生效。' : projects ? '' : '成员身份由当前织域名册核验。';
    $('rail-note').hidden = projects || messages;
    $('footer-context').textContent = tab ? workKinds[tab.kind] : settings ? '当前设备 ' + (local.name || '本机') : projects ? projectView.context() : storage ? '存储 · 文件浏览器' : messages ? '消息 · 设备会话' : overview ? '资源总览' : cloud ? '云盘管理' : '设备';
    $('footer-version').textContent = local.version ? 'Weviar ' + local.version : '';
    $('mesh-settings').disabled = false;
    $('refresh').disabled = Boolean(operation);
    $('retire-member').disabled = !devices.get(layout.selected)?.incarnation || layout.selected === LOCAL || Boolean(operation);
    $('settings-view').hidden = layout.active !== SETTINGS;
    $('storage-view').hidden = layout.active !== STORAGE;
    $('device-view').hidden = layout.active !== DEVICE;
    $('overview-view').hidden = !overview;
    $('cloud-view').hidden = !cloud;
    $('work-view').hidden = !tab;
    if (tab) renderWork(tab);
    else if (layout.active === SETTINGS) renderSettings();
    else if (layout.active === STORAGE) { storageView.show(); refreshCloud(); }
    else if (projects) projectView.show();
    else if (overview) renderOverview();
    else if (cloud) renderCloud();
    else if (agents) $('footer-context').textContent = 'Agent · 会话与派单';
    else if (!messages) renderDevice();
}

async function api(payload, {signal} = {}) {
    const response = await fetch('/api/nodes', payload ? {
        method: 'POST',
        headers: {'Content-Type': 'application/json', 'X-Workbench-Node': snapshot.csrf,
            ...(payload.id==='agent.claude.attach'||payload.arguments?.inline_images?{'X-Weviar-Attachments':'1'}:{})},
        body: JSON.stringify(payload), signal
    } : {cache: 'no-store', headers: snapshot?.csrf ? {'X-Workbench-Node': snapshot.csrf} : {}});
    const value = await response.json().catch(() => null);
    if (!response.ok) {
        const error = new Error(value?.error || '节点服务请求失败。');
        error.status = response.status;
        throw error;
    }
    if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('节点服务返回了无效的响应。');
    return value;
}

let panelEvents = null, panelLive = false, panelRevision = 0;
let nextStream = 0;

function stopPanelEvents() {
    panelEvents?.close();
    panelEvents = null;
    panelLive = false;
    storageView.setStatusStream(false);
}

function startPanelEvents() {
    if (panelEvents || !snapshot || document.hidden || exitStatus || typeof EventSource !== 'function' || Date.now() < nextStream) return;
    const events = new EventSource('/api/nodes-events');
    panelEvents = events;
    const receive = (event, full) => {
        if (events !== panelEvents || exitStatus) return;
        try {
            const data = JSON.parse(event.data);
            if (!full && !panelLive) return;
            panelLive = true;
            panelRevision++;
            storageView.setStatusStream(true);
            if (data.storage_status) {
                overviewFallbackJobs = null;
                storageView.receiveStatus(data.storage_status);
            }
            applySnapshot(full ? data : {...snapshot, ...data}, data);
        } catch {
            events.onerror();
        }
    };
    events.addEventListener('snapshot', event => receive(event, true));
    events.addEventListener('patch', event => receive(event, false));
    events.onerror = () => {
        if (events !== panelEvents) return;
        stopPanelEvents();
        nextStream = Date.now() + 8000;
        nextRead = 0;
        if (!document.hidden) update();
    };
}

function applySnapshot(value, changes = value) {
    if (!value.local || !Array.isArray(value.peers)) throw new Error('节点状态格式无效。');
    if (installedVersion && value.local.version !== installedVersion) {
        location.reload();
        return;
    }
    installedVersion = value.local.version;
    if (snapshot && changes.mesh && value.mesh?.domain !== snapshot.mesh?.domain) {
        $('mesh-application').value = $('mesh-code').value = '';
        $('mesh-request-result').hidden = true;
    }
    if (changes.mesh || changes.peers || changes.storage_devices || changes.directory || changes.local || !snapshot) {
        clearChangedConnections(snapshot, value);
        devices = indexDevices(value);
        storageView.sync(value);
    }
    const firstSnapshot = !snapshot;
    snapshot = value;
    if (firstSnapshot && value.ai_runtime) window.initAiRuntime?.(api);
    updateInProgress = ['checking', 'downloading', 'switching'].includes(value.update?.phase);
    nextRead = Date.now() + (value.busy || updateInProgress || value.peers.some(peer => peer.checking) ? 1500 : 8000);
    connectionError = '';
    renderConnection();
    if (changes.management_jobs) document.dispatchEvent(new Event('wevia-management-jobs'));
    if (changes.mesh || changes.local || changes.peers || changes.directory || changes.storage_devices || changes.update || changes.busy !== undefined ||
            changes.claude_discovery || changes.agent_skills || changes.custom_name !== undefined || changes.message !== undefined ||
            changes.autostart !== undefined || changes.launcher_update) {
        render();
    } else if (!changes.local_resources && changes.storage_status && layout.active === OVERVIEW) {
        drawOverviewTransfers();
    } else if (changes.local_resources) {
        if (layout.active === OVERVIEW) renderOverview();
        else if (layout.active === DEVICE && $('phone-main').hidden) renderResources();
    }
}

function load() {
    if (reading) return reading;
    const revision = panelRevision;
    reading = api().then(value => {
        if (exitStatus) {
            nextRead = Date.now() + 1500;
            return;
        }
        if (!panelLive || revision === panelRevision) applySnapshot(panelLive ? {...snapshot, ...value} : value, value);
        startPanelEvents();
    }).catch(error => {
        if (exitStatus) {
            if (error instanceof TypeError) {
                exitStatus = 'stopped';
                render();
            } else {
                nextRead = Date.now() + 1500;
            }
            return;
        }
        if (panelLive && revision !== panelRevision) return;
        nextRead = Date.now() + (updateInProgress ? 1500 : 8000);
        $('console-loading').hidden = true;
        connectionError = updateInProgress ? '更新正在重启织域节点，正在重新连接…'
            : '无法读取本机节点服务。请确认节点程序已启动，页面会自动重试。';
        renderConnection();
    }).finally(() => { reading = null; });
    return reading;
}

async function perform(payload, complete, failed) {
    if (operation || exitStatus || !snapshot) return;
    operation = payload.action;
    render();
    try {
        const value = await api(payload);
        if (payload.action === 'exit-node') {
            exitStatus = 'stopping';
            stopPanelEvents();
            nextRead = 0;
            return;
        }
        if (reading) await reading;
        await load();
        complete?.(value);
    } catch (error) {
        if (error.status === 403 || payload.action === 'set-autostart') await load();
        if (failed) failed(error.message);
        else show('operation-message', error.message, 'danger');
    } finally {
        operation = '';
        render();
    }
}

function supportsWslSelection(endpoint) {
    const device = endpoint === LOCAL ? snapshot?.local : findPeer(endpoint)?.result?.node;
    return device?.capabilities?.includes('terminal.wsl.v1');
}

async function chooseTerminal(endpoint, connection, persistent) {
    const dialog = $('terminal-shell-dialog');
    if (operation || exitStatus || !snapshot || choosingTerminal) return null;
    if (!supportsWslSelection(endpoint)) return '';
    choosingTerminal = true;
    try {
        let options, failure;
        await perform({action:'terminal-shells', endpoint, connection}, value => { options = value; }, message => { failure = message; });
        const stillBound = () => endpoint === LOCAL || findPeer(endpoint)?.connection === connection;
        if (!stillBound() || (!options && !failure)) return null;
        if (options && !options.wsl_distributions.length) return '';
        const select = $('terminal-shell-select');
        select.replaceChildren(new Option(persistent ? 'Windows PowerShell' : 'Windows SSH 终端', ''));
        const available = !persistent || options?.persistent_wsl;
        for (const name of options?.wsl_distributions || []) {
            const option = new Option('WSL · ' + name, name);
            option.disabled = !available;
            select.append(option);
        }
        const note = $('terminal-shell-note');
        note.hidden = available && !failure;
        note.textContent = failure || '更新目标账户的持久终端服务后可新建 WSL 会话。';
        return await new Promise(resolve => {
            const listeners = new AbortController();
            function finish(event, value) {
                event.preventDefault();
                listeners.abort();
                dialog.close();
                resolve(value);
            }
            dialog.addEventListener('submit', event => {
                finish(event, event.submitter?.value === 'open' && stillBound() ? select.value : null);
            }, {signal:listeners.signal});
            dialog.addEventListener('cancel', event => finish(event, null), {signal:listeners.signal});
            dialog.showModal();
        });
    } finally {
        choosingTerminal = false;
    }
}

async function openTerminal(peer) {
    if (isPhone(peer, sharedDevice(peer.endpoint))) return;
    const distribution = await chooseTerminal(peer.endpoint, peer.connection, false);
    if (distribution === null || operation) return;
    const key = openTab('terminal', peer);
    const pending = {phase: 'opening'};
    terminalResults.set(key, pending);
    perform({action: 'terminal', endpoint: peer.endpoint, connection: peer.connection,
        wsl_distribution: distribution || undefined}, result => {
        if (terminalResults.get(key) !== pending) return;
        terminalResults.set(key, {
            phase: result.launched ? 'launched' : 'manual', message: result.message, command: result.ssh_command
        });
    }, message => {
        if (terminalResults.get(key) === pending) terminalResults.set(key, {phase: 'failed', message});
    });
}

for (const [id,icon] of [['mesh-settings','link'],['refresh','refresh'],['device-settings','settings'],
    ['back-device','back'],['exit-node','power'],['node-rail-toggle','sidebar'],['node-details-toggle','details'],
    ['mesh-copy','copy'],['copy-local-id','copy']]) decorateButton($(id), icon);
$('overview-refresh').addEventListener('click',()=>{perform({action:'refresh-resources'});refreshCloud(true);});
decorateButton($('local-settings'),'settings').addEventListener('click',()=>activate(SETTINGS));
$('overview-manage').textContent='管理本机';
$('overview-manage').addEventListener('click', () => nodeManagement.open(LOCAL));
$('device-overview').addEventListener('click',()=>activate(OVERVIEW));
$('overview-reprobe').addEventListener('click', () => perform({action:'recheck'}));
$('overview-members').addEventListener('click', () => { settingCategory = 'members'; activate(SETTINGS); });
$('phone-control').addEventListener('click', () => {
    const peer = findPeer(layout.selected);
    if (!operation && peer?.connection && !$('phone-control').hidden && !$('phone-control').disabled)
        openAndroidControl(peer, sharedDevice(layout.selected));
});
$('phone-storage').addEventListener('click', () => {
    const storage = phoneStorage();
    if (storage?.connection) openDeviceStorage(layout.selected, undefined, storage.connection);
});
$('phone-message').addEventListener('click', () => {
    const member = sharedDevice(layout.selected);
    if ($('phone-message').hidden || !member?.member || !member.incarnation) return;
    messagesPage().select({endpoint:layout.selected,member:member.member,incarnation:member.incarnation});
    activate(MESSAGES);
});
$('device-terminal').addEventListener('click', () => {
    const peer = findPeer(layout.selected);
    if (peer) openTerminal(peer);
    else if (layout.selected === LOCAL) openTab('sessions', {endpoint:LOCAL, name:snapshot.local.name});
});
$('overview-devices-link').addEventListener('click',()=>activate(DEVICE));
$('overview-cloud').addEventListener('click',()=>activate(CLOUD));
$('cloud-refresh').addEventListener('click',()=>refreshCloud(true));
$('cloud-back-storage').addEventListener('click',()=>activate(fromCloud));
$('device-open-storage').addEventListener('click',()=>openDeviceStorage(layout.selected));
$('cloud-policy-form').addEventListener('submit',saveCloudPolicy);
for(const id of ['cloud-policy-close','cloud-policy-cancel'])$(id).addEventListener('click',()=>$('cloud-policy-dialog').close());
for(const [id,ico] of [['overview-refresh','refresh'],['overview-devices-link','computer'],['cloud-refresh','refresh'],['cloud-back-storage','folder']])decorateButton($(id),ico);
$('node-rail-toggle').addEventListener('click', () => { railClosed = !railClosed; render(); });
$('node-details-toggle').addEventListener('click', () => {
    deviceDetails = !deviceDetails;
    if (deviceDetails) $('connection-details').open = true;
    render();
});
$('device-settings').addEventListener('click', () => { settingCategory = 'ssh'; activate(SETTINGS); });
$('back-device').addEventListener('click', () => activate(pages.some(([id])=>id===fromSettings)||layout.tabs.some(tab=>keyFor(tab)===fromSettings)?fromSettings:DEVICE));
$('mesh-settings').addEventListener('click', () => { settingCategory = 'members'; activate(SETTINGS); });
$('mesh-create').addEventListener('click', () => perform({action:'mesh-create'}));
$('mesh-native-enable').addEventListener('click', enableNativeMember);
$('mesh-request').addEventListener('click', () => perform({action:'mesh-join-request'}, reply => {
    if (snapshot.mesh?.domain) return;
    $('mesh-code').value = reply.code;
    const minutes = Math.ceil(reply.expires_in / 60);
    $('mesh-code-label').textContent = Number.isFinite(minutes) ? '本机入域申请码 · ' + minutes + ' 分钟内有效' : '本机入域申请码';
    $('mesh-request-result').hidden = false;
}));
$('mesh-copy').addEventListener('click', () => copyValue($('mesh-code').value, $('mesh-code')));
$('mesh-application').addEventListener('input', () => { $('mesh-accept').disabled = Boolean(operation) || !previewApplication(); });
$('mesh-accept-form').addEventListener('submit', event => {
    event.preventDefault();
    if (!previewApplication() || !snapshot?.mesh?.domain) return;
    const code = $('mesh-application').value.trim();
    perform({action:'mesh-accept', code}, () => {
        if ($('mesh-application').value.trim() === code) $('mesh-application').value = '';
        show('operation-message', '已接纳设备。');
    });
});
$('mesh-leave').addEventListener('click', async () => {
    const domain = snapshot.mesh?.domain;
    if (await WeviarUI.confirm({title: '本机退出织域', description: '让本机退出当前织域？',
        impact: '将撤销本次入域的访问授权。', confirmLabel: '退出织域'}) && domain && snapshot.mesh?.domain === domain) {
        return perform({action:'mesh-leave'});
    }
});
$('mesh-admin').addEventListener('click', async () => {
    if (await WeviarUI.confirm({title: '配置 SSH 授权助手', description: '允许织域按成员名册维护 Windows 共享管理员 SSH 公钥？',
        impact: 'Windows 将请求一次管理员批准。', confirmLabel: '安装助手'}))
        perform({action:'mesh-enable-shared-admin'});
});
$('retire-member').addEventListener('click', () => retireMember(devices.get(layout.selected)));
$('copy-local-id').addEventListener('click', () => copyValue(snapshot.directory_self || snapshot.local.endpoint));
$('launcher-register').addEventListener('click', () => {
    const path = prompt('填写原安装目录中用于双击的 Wevia.exe 或 wevia 的完整路径：',snapshot.launcher_update?.path || '');
    if (path?.trim()) perform({action:'launcher-register',path:path.trim()});
});
$('launcher-refresh').addEventListener('click', () => perform({action:'launcher-refresh'}));
$('autostart-toggle').addEventListener('click', () => {
    const enabled = !snapshot.autostart.enabled;
    perform({action:'set-autostart',enabled}, () => {
        show('operation-message', enabled ? '下次登录 Windows 时将自动启动织域。' : '已关闭自动启动，本机节点继续运行。');
    });
});
$('wevia-update-check').addEventListener('click', () => perform({action:'update-check'}, () => { nextRead = 0; }));
$('wevia-update-install').addEventListener('click', () => {
    const version = snapshot.update?.latest;
    if (version) {
        perform({action:'update-install', version}, () => { nextRead = 0; });
    }
});
$('exit-node').addEventListener('click', async () => {
    if (await WeviarUI.confirm({title: '停止本机服务', description: '停止当前节点的服务？',
        impact: '节点将断开连接，独立持久会话会继续运行。', confirmLabel: '停止服务'})) return perform({action: 'exit-node'});
});
$('exit-node-service').addEventListener('click', () => $('exit-node').click());
$('work-terminal-open').addEventListener('click', () => {
    const tab = layout.tabs.find(item => keyFor(item) === layout.active);
    const peer = tab?.kind === 'terminal' && findPeer(tab.endpoint);
    if (peer) openTerminal(peer);
});
$('agent-settings').addEventListener('click', showAgentDialog);
$('claude-sdk-manage').addEventListener('click',()=>nodeManagement.open(LOCAL,'agents'));
$('detect-claude').addEventListener('click', () => perform({action: 'detect-claude'}));
$('name-form').addEventListener('submit', event => {
    event.preventDefault();
    perform({action:'rename-node', name:$('node-name').value}, () => show('operation-message', '设备名称已保存。'));
});
$('copy-mcp').addEventListener('click', () => copyValue($('mcp-address').value, $('mcp-address')));
$('refresh').addEventListener('click', () => perform({action: 'recheck'}, () => show('operation-message', '已请求重新探测设备。')));
$('local-form').addEventListener('submit', event => {
    event.preventDefault();
    perform({action: 'enable', ssh_port: Number($('local-port').value)}, () => show('operation-message', '已请求启用本机接入。'));
});
$('disable').addEventListener('click', () => perform({action: 'disable'}, () => show('operation-message', '已请求停止本机接入。')));
$('copy-command').addEventListener('click', async () => {
    const input = $('work-command');
    try {
        await navigator.clipboard.writeText(input.value);
        show('operation-message', '已复制 SSH 连接命令。');
    } catch {
        input.focus();
        input.select();
        show('operation-message', '已选中连接命令。请使用系统复制快捷键。');
    }
});

async function update() {
    if (document.hidden || exitStatus === 'stopped') return;
    if (!exitStatus && snapshot && layout.active === STORAGE) storageView.show();
    if (snapshot && [OVERVIEW,CLOUD,STORAGE].includes(layout.active)) refreshCloud();
    if (snapshot && layout.active === PROJECTS) projectView.show();
    if (!panelLive && Date.now() >= nextRead) await load();
    startPanelEvents();
    if (snapshot && !panelLive && layout.active === OVERVIEW && !exitStatus) {
        const jobs = await storageView.refreshTransferSummary();
        if (!panelLive && layout.active === OVERVIEW) {
            overviewFallbackJobs = jobs;
            drawOverviewTransfers();
        }
    }
}
document.addEventListener('visibilitychange', () => {
    if (document.hidden) stopPanelEvents();
    else {
        nextRead = 0;
        update();
    }
});
WeviarUI.setCommands(() => {
    if (!snapshot || exitStatus) return [];
    const commands = pages.map(([key, label]) => ({label, hint: '工作区', run: () => activate(key)}));
    const localId = snapshot.directory_self || snapshot.local.endpoint;
    for (const device of [{id: LOCAL, name: snapshot.local.name || '本机'}, ...devices.values()]) {
        if (device.id === localId) continue;
        commands.push({label: device.name || device.id, hint: '设备', run() {
            if (device.id === LOCAL || devices.has(device.id)) selectDevice(device.id);
        }});
    }
    const endpoint = layout.selected;
    const canManage = () => {
        const peer = findPeer(endpoint);
        return endpoint === LOCAL || (peer?.result?.node || peer?.last_node)?.capabilities?.includes('node.management.v1');
    };
    if (canManage()) {
        commands.push({label: '节点管理', hint: endpoint === LOCAL ? (snapshot.local.name || '本机') : sharedDevice(endpoint)?.name || '',
            run: () => { if (canManage()) nodeManagement.open(endpoint); }});
    }
    return commands;
});
setInterval(update, 2000);
render();
update();

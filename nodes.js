'use strict';

const $ = id => document.getElementById(id);
const STORE = 'workbench.console.v1';
const DEVICE = 'devices';
const SETTINGS = 'settings';
const STORAGE = 'storage';
const LOCAL = 'local';
const OVERVIEW = 'overview';
const CLOUD = 'cloud';
const endpointPattern = /^[a-f0-9]{64}$/i;
const workKinds = {terminal: 'SSH 终端', sessions: '终端会话', claude: 'Claude Code'};
const capabilityNames = {'agent.claude-code': 'Claude Code', 'agent.codex': 'Codex'};
const workbenchUrl = 'http://127.0.0.1:18765/';
const platform = value => ({windows: 'Windows', linux: 'Linux', darwin: 'macOS'}[value] || '');
const route = value => ({direct: 'Iroh IP 直连', relay: 'Iroh 公共中继'}[value] || '未报告');
const time = value => Number.isFinite(Date.parse(value)) ? new Date(value).toLocaleString() : '尚未记录';
const fresh = peer => Date.now() - Date.parse(peer.last_checked) < 120000;
const keyFor = tab => tab.kind + ':' + tab.endpoint;

let snapshot;
let devices = new Map();
let reading;
let operation = '';
let importedInvitation = null;
const sshAccountPattern = /^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/;
let exitStatus = '';
let nextRead = 0;
let nextCheck = 0;
let portValue;
let renderedDevice;
let installedVersion;
let updateInProgress = false;
let settingCategory = 'ssh', railClosed = false, deviceDetails = true;
const selectedSessions = new Map();
const settingCategories = [
    ['name','设备名称','computer','设置同步到共享设备目录的本机名称。'],
    ['ssh','SSH 接入','shield','管理本机的接入状态、SSH 端口及公钥授权。'],
    ['pairs','本机配对','link','管理本机已授权的设备连接。'],
    ['agent','Agent 接入','bot','管理本机 Agent 的接入地址及兼容 Skill。'],
    ['claude','Claude Code','code','检测本机执行账户的 Claude Code 和登录状态。'],
    ['updates','织域更新','refresh','检查并安装此设备的织域更新。'],
];
const rendered = new Map();
const terminalResults = new Map();
const sessionPanels = new Map();

function readLayout() {
    const fallback = {selected: '', active: OVERVIEW, tabs: []};
    try {
        const data = JSON.parse(localStorage.getItem(STORE));
        if (!data || !Array.isArray(data.tabs)) return fallback;
        const tabs = [];
        for (const row of data.tabs) {
            if (!row || typeof row.kind !== 'string' || !Object.hasOwn(workKinds, row.kind)
                || typeof row.endpoint !== 'string'
                || (!endpointPattern.test(row.endpoint) && !(['sessions','claude'].includes(row.kind) && row.endpoint === LOCAL))) continue;
            if (tabs.some(tab => keyFor(tab) === keyFor(row))) continue;
            tabs.push({kind: row.kind, endpoint: row.endpoint, label: String(row.label || '')});
        }
        return {
            selected: typeof data.selected === 'string' ? data.selected : '',
            active: [SETTINGS, STORAGE, OVERVIEW, CLOUD, DEVICE].includes(data.active) || tabs.some(tab => keyFor(tab) === data.active) ? data.active : DEVICE,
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

function show(id, message) {
    const element = $(id);
    element.textContent = message || '';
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
        else show('operation-message', '无法访问剪贴板，请手动复制。');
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
    const rows = new Map((panel.directory || []).map(device => [device.id, device]));
    for (const peer of panel.peers) {
        if (!rows.has(peer.endpoint)) {
            const node = peer.result?.node;
            rows.set(peer.endpoint, {...node, id: peer.endpoint,
                name: node?.name || peer.name || peer.endpoint.slice(0, 12)});
        }
    }
    return rows;
}

function sharedDevice(endpoint) {
    return devices.get(endpoint);
}

function clearChangedConnections(previous, next) {
    const accounts = new Map(next.peers.map(peer => [peer.endpoint, peer.ssh_user]));
    const connections = new Map((next.storage_devices || []).map(source => [source.id, source.connection]));
    const oldConnections = new Map((previous?.storage_devices || []).map(source => [source.id, source.connection]));
    for (const peer of previous?.peers || []) {
        const oldConnection = oldConnections.get('peer/' + peer.endpoint);
        const changed = oldConnection && oldConnection !== connections.get('peer/' + peer.endpoint);
        if (!accounts.has(peer.endpoint) || accounts.get(peer.endpoint) !== peer.ssh_user || changed) {
            terminalResults.delete(keyFor({kind: 'terminal', endpoint: peer.endpoint}));
            sessionPanels.delete(keyFor({kind: 'sessions', endpoint: peer.endpoint}));
            selectedSessions.delete(keyFor({kind: 'sessions', endpoint: peer.endpoint}));
        }
    }
}

function peerName(peer) {
    return sharedDevice(peer.endpoint)?.name || peer.result?.node?.name || peer.name
        || layout.tabs.find(tab => tab.endpoint === peer.endpoint)?.label || peer.endpoint.slice(0, 12);
}

function peerState(peer) {
    if (peer.checking) return {label: '正在探测', tone: 'warn', hint: '正在核对 SSH 登录和对端节点服务。'};
    if (peer.directory_retired)
        return {label:'目录已退役',tone:'warn',hint:'共享目录已标记退役。本机原有 SSH 配对保留，可在连接设置中取消。'};
    if (!peer.last_checked) return {label: '尚未探测', tone: 'none', hint: '可以探测连接，也可以直接尝试打开终端。'};
    if (!fresh(peer)) return {label: '状态待更新', tone: 'warn', hint: '上次探测结果已过期。重新探测可确认设备当前状态。'};
    if (peer.result?.node) return {label: '在线', tone: 'good', hint: peer.result.message || ''};
    if (peer.result?.ssh_connected) {
        return {label: '仅 SSH 可达', tone: 'warn', hint: peer.result.message || 'SSH 可以登录，尚未读到对端的节点信息。'};
    }
    return {label: '连接失败', tone: 'error', hint: '最近一次 SSH 探测失败。请核对对端接入状态、SSH 账号和公钥授权，再探测或重试。'};
}

function peerFacts(peer, includeId = true) {
    return [
        ['SSH 账号', peer.ssh_user],
        ['连接路径', peer.result ? route(peer.result.route) : '未确认'],
        ['最近探测', time(peer.last_checked)],
        ['最后连通', time(peer.last_seen)],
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

function activate(key) {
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

function legacyClaude(peer) {
    return Boolean(peer && snapshot.local.mode === 'workbench' && snapshot.workbench_endpoint === peer.endpoint);
}

function canOpenClaude(peer, local = false) {
    const target = local ? snapshot.local : peer?.result?.node;
    return legacyClaude(peer) || Boolean(target?.capabilities?.includes('agent.claude-code.console'));
}

function syncConsoleLink(className = 'button') {
    const link = create('a', '打开同步协作台', className);
    link.href = workbenchUrl;
    link.target = '_blank';
    link.rel = 'noopener';
    return link;
}

function claudeLink(peer, local = false) {
    const target = local ? {endpoint:LOCAL,name:snapshot.local.name || '本机'} : peer;
    if (legacyClaude(peer) && !peer.result?.node?.capabilities?.includes('agent.claude-code.console')) {
        const link = syncConsoleLink('button primary');
        link.addEventListener('click', () => openTab('claude', target));
        return link;
    }
    const open = button('打开节点控制台', () => {
        if (operation) return;
        const tab = window.open('about:blank', '_blank');
        if (tab) tab.opener = null;
        openTab('claude', target);
        perform({action:'claude-open', endpoint:target.endpoint}, result => {
            if (tab && !tab.closed) tab.location.replace(result.url);
            else location.assign(result.url);
        }, error => {
            if (tab && !tab.closed) tab.close();
            show('operation-message', error);
        });
    }, 'primary');
    open.disabled = Boolean(operation);
    return open;
}

function renderTabs() {
    const state = [{key: OVERVIEW, label: '总览'}, {key: DEVICE, label: '设备'}, {key: STORAGE, label: '存储'}, {key: CLOUD, label: '云盘管理'}, {key: SETTINGS, label: '本机连接设置'}, ...layout.tabs.map(tab => {
        const peer = findPeer(tab.endpoint);
        const name = tab.endpoint === LOCAL ? snapshot?.local.name : sharedDevice(tab.endpoint)?.name;
        return {key: keyFor(tab), label: (name || (peer ? peerName(peer) : tab.label || tab.endpoint.slice(0, 12))) + ' · ' + workKinds[tab.kind]};
    })];
    updateList('workspace-tabs', [state, layout.active], () => state.map(row => {
        const group = create('div', '', 'tab-group');
        group.dataset.selected = String(layout.active === row.key);
        const tab = button(row.label, () => activate(row.key), 'tab');
        if (![DEVICE, STORAGE, SETTINGS, OVERVIEW, CLOUD].includes(row.key)) decorateButton(tab, row.key.startsWith('claude:') ? 'code' : 'terminal');
        if (layout.active === row.key) tab.setAttribute('aria-current', 'page');
        group.append(tab);
        if (![DEVICE, STORAGE, SETTINGS, OVERVIEW, CLOUD].includes(row.key)) {
            const close = button('×', () => closeTab(row.key), 'close-tab');
            close.setAttribute('aria-label', '关闭 ' + row.label);
            group.append(close);
        }
        return group;
    }));
}

function renderSidebar() {
    const chosen = layout.tabs.find(tab => keyFor(tab) === layout.active)?.endpoint || layout.selected;
    const shared = [...devices.values()].filter(device => device.id !== snapshot.directory_self);
    const rows = [{
        id: LOCAL, identity: snapshot.directory_self || snapshot.local.endpoint || LOCAL, name: snapshot.local.name || '本机',
        note: [platform(snapshot.local.platform), '当前设备'].filter(Boolean).join(' · '),
        hint: '本机', group: 'local', tone: snapshot.local.running ? 'good' : 'none'
    }, ...shared.map(device => {
        const peer = findPeer(device.id);
        const state = peer ? peerState(peer) : {label: '未在本机配对', tone: 'none'};
        return {id: device.id, identity: device.id, name: device.name, tone: state.tone,
            group: peer ? 'paired' : 'shared', hint: peer ? '' : '未配对',
            note: [platform(device.platform), state.label].filter(Boolean).join(' · ')};
    })].sort((left,right) => left.identity.localeCompare(right.identity));
    updateList('devices', [rows, chosen], () => {
        const groups = [];
        for (const [key, label] of [['local','当前设备'],['paired','已配对设备'],['shared','共享设备 · 未配对']]) {
            const group = create('section', '', 'device-group');
            const heading = create('div', label, 'rail-heading');
            group.append(heading);
            for (const row of rows.filter(item => item.group === key)) {
                const control = button('', () => selectDevice(row.id), 'device-button' + (row.tone === 'error' ? ' offline' : ''));
                control.setAttribute('aria-pressed', String(row.id === chosen));
                control.setAttribute('aria-label', row.name + ' · ' + row.note);
                control.title = row.name + ' · ' + row.note;
                control.append(consoleIcon('computer'), create('span', row.name, 'device-label'));
                if (row.hint) control.append(create('span', row.hint, 'device-hint'));
                else {
                    const marker = create('span', '', 'indicator');
                    marker.dataset.tone = row.tone;
                    marker.setAttribute('aria-hidden', 'true');
                    control.append(marker);
                }
                group.append(control);
            }
            if (group.children.length > 1 || key === 'paired') {
                if (key === 'paired' && group.children.length === 1) group.append(create('p', '尚未配对设备', 'rail-empty quiet'));
                groups.push(group);
            }
        }
        return groups;
    });
}

function capability(title, description, action) {
    const row = create('div', '', 'capability');
    const content = create('div', '', 'cap-content');
    const kind = {'终端会话':'terminal','SSH 终端':'link','Claude Code':'code','Codex':'bot',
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
    updateList('settings-nav', [settingCategory], () => [
        ['本机', settingCategories.slice(0,2)],
        ['设备与 Agent', settingCategories.slice(2,5)],
        ['维护', settingCategories.slice(5)],
    ].map(([label, items]) => {
        const group = create('section', '', 'device-group');
        group.append(create('div', label, 'rail-heading'));
        for (const [key,title,icon] of items) {
            const control = button('', () => { settingCategory = key; render(); }, 'device-button');
            control.setAttribute('aria-pressed', String(settingCategory === key));
            control.append(consoleIcon(icon), create('span', title, 'device-label'));
            group.append(control);
        }
        return group;
    }));
    const [, title, icon, description] = settingCategories.find(([key]) => key === settingCategory);
    $('settings-title').textContent = title;
    $('settings-crumb').textContent = title;
    $('settings-description').textContent = description;
    updateList('settings-icon', icon, () => [consoleIcon(icon)]);
    for (const [key] of settingCategories) $('setting-' + key).hidden = key !== settingCategory;
}

function resourceBytes(value) {
    if (!Number.isFinite(value) || value < 0) return '未知';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
    return new Intl.NumberFormat('zh-CN', {maximumFractionDigits: 1}).format(value) + ' ' + units[unit];
}

function availableSpaceText(value, estimated) {
    if (!Number.isFinite(value)) return '可用容量未知';
    return (estimated ? '约 ' : '') + resourceBytes(value) + ' 可用';
}

function resourcePercent(value) {
    return Number.isFinite(value) && value >= 0 && value <= 100 ? Math.round(value) + '%' : '未知';
}

function resourceRows() {
    const local = snapshot.local_resources;
    const old = value => !value || !Number.isFinite(value.sampled_at) ||
        Math.abs(Date.now() / 1000 - value.sampled_at) > 60;
    return [{id: LOCAL, name: snapshot.local.name || '本机', sample: local, stale: old(local)},
        ...snapshot.peers.map(peer => {
            const sample = peer.result?.resources || peer.last_resources;
            return {id: peer.endpoint, name: peerName(peer), sample,
                stale: !peer.result?.resources || !fresh(peer) || old(sample)};
        })];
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
function resourceState(row){
    if(!row.sample) return statusText('未上报','none');
    if(row.stale)return statusText('上次采样','warn');
    return statusText(row.id===LOCAL?'本机':'在线','good');
}
function volumeName(d){return d.name&&d.name!==d.path?d.path+' · '+d.name:d.path;}
function openDeviceStorage(id,path){
    const source=id===LOCAL?'local':'peer/'+id;
    activate(STORAGE);
    storageView.openLocation(source,path);
}
function metricCard(label,main,detail,used,total){
    return el('div','metric-card panel',small(label),el('strong','metric-main',main),bar(used,total,label),el('p','metric-sub quiet',detail));
}
function renderResources(){
    const current=resourceRows().find(row=>row.id===layout.selected),s=current?.sample;
    const note=s?((current.stale?'上次采样 · ':'采样 · ')+new Date(s.sampled_at*1000).toLocaleTimeString()):'未上报';
    $('device-sample-time').textContent=note;
    $('device-open-storage').disabled=!current;
    updateList('resource-detail',[layout.selected,current],()=>{
        if(!s)return [el('div','panel missing-info',current?'等待节点资源采样。':'请先配对设备以获取资源数据。')];
        const items=[metricCard('CPU · '+(s.cpu?.logical??'未知')+' 逻辑核',resourcePercent(s.cpu?.percent),s.cpu?.model||'型号未知',s.cpu?.percent,100),
            metricCard('内存 · 可用 / 总量',amountPair(s.memory?.available,s.memory?.total),memoryDetail(s.memory),s.memory?.used,s.memory?.total)];
        for(const g of s.gpus||[]){
            const box=metricCard('GPU · 利用率',resourcePercent(g.percent),g.name,g.percent,100);
            box.append(el('div','gpu-memory',small('显存'),el('strong','',amountPair(g.memory?.used,g.memory?.total)),bar(g.memory?.used,g.memory?.total,'显存占用')));
            items.push(box);
        }
        if(!(s.gpus||[]).length)items.push(metricCard('GPU','未上报','无可用遥测',null,null));
        return items;
    });
    $('device-volume-count').textContent=(s?.disks?.length||0)+' 个卷';
    updateList('device-disks',[layout.selected,current],()=>{
        if(!s?.disks?.length)return [el('p','missing-info quiet','未取得磁盘信息。')];
        const rows=s.disks.map(d=>el('tr','',rowCell(el('div','volume-title',el('strong','',d.path),small(d.name===d.path?'':d.name||''))),
            rowCell(resourceBytes(d.total)),rowCell(resourceBytes(d.used)),rowCell(el('strong','',resourceBytes(d.available))),
            rowCell(el('div','table-meter',bar(d.used,d.total,'磁盘占用'),small(validPct(d.used,d.total)))),rowCell(button('浏览',()=>openDeviceStorage(current.id,d.path),'text-button'))));
        return [makeTable(['磁盘 / 卷','总量','已用','可用','占用率','操作'],rows,'data-table disk-table')];
    });
}
let cloudData = null, cloudRequest = null, cloudSelected = '', cloudFetched = 0, cloudEditing = null;
let cloudCapacityLoading = false, cloudError = '';
const cloudCapacities = new Map();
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
    root.append(small(hasTotal || Number.isFinite(q?.used) ? '已用 ' + resourceBytes(q.used) : (warning || '服务商未提供')));
    if (stale) root.append(small('上次采样'));
    return root;
}
function cloudName(c){
    return el('div','cloud-name',el('strong','',c.name),small(quotaPressure(c)?'额度接近上限':c.usage.upload.running||c.usage.download.running?'传输中':'Rclone 远端',quotaPressure(c)?'limit-text':''));
}
function publishCloud() {
    if (!cloudData) return;
    cloudData.remotes = cloudData.remotes.map(remote => {
        const cached = cloudCapacities.get(remote.name);
        const capacity = cached?.value;
        return {...remote, quota: capacity?.quota || {}, capacity_warning: capacity?.warning,
            capacity_sampled_at: capacity?.sampled_at,
            capacity_stale: Boolean(capacity?.sampled_at && Object.keys(capacity.quota || {}).length &&
                (capacity.stale || Date.now() >= cached.expires))};
    });
    storageView.setCloudRows(cloudData.remotes);
    if (layout.active === CLOUD) drawCloud();
    if (layout.active === OVERVIEW) drawOverviewClouds();
}

async function refreshCloudCapacities(force = false) {
    if (cloudCapacityLoading || !cloudData) return;
    const names = cloudData.remotes.map(row => row.name).filter(name =>
        force || !cloudCapacities.has(name) || Date.now() >= cloudCapacities.get(name).expires);
    if (!names.length) return;
    cloudCapacityLoading = true;
    const worker = async () => {
        while (names.length) {
            const name = names.shift();
            if (!cloudData.remotes.some(row => row.name === name)) continue;
            let value;
            try {
                value = await api({action: 'storage-cloud-capacity', remote: name, refresh: force});
            } catch (error) {
                value = {...cloudCapacities.get(name)?.value, warning: error.message, stale: true};
            }
            if (!cloudData.remotes.some(row => row.name === name)) continue;
            cloudCapacities.set(name, {value, expires: Date.now() + (value.warning ? 30000 : 120000),
                receivedAt: performance.now()});
            publishCloud();
        }
    };
    try { await Promise.all([worker(), worker()]); }
    finally { cloudCapacityLoading = false; }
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
            const data = await api({action: 'storage-cloud-summary'});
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
function renderOverview(){
    const rows=resourceRows();
    const ready=rows.filter(r=>r.sample&&!r.stale);
    $('overview-count').textContent=rows.length+' 台';
    updateList('overview-summary',rows,()=>[
        summaryItem('可用节点',ready.length+' / '+rows.length,'含当前设备 · '+(rows.length-ready.length)+' 台待更新'),
        summaryItem('在线逻辑核心',String(sumReported(ready.map(r => r.sample.cpu?.logical)) ?? '未知'),'按已上报核心数汇总'),
        summaryItem('在线可用内存',resourceBytes(sumReported(ready.map(r => r.sample.memory?.available))),'含系统估计可回收内存'),
        summaryItem('在线可用独显显存',resourceBytes(sumReported(ready.flatMap(r => (r.sample.gpus || []).map(g => g.memory?.available)))),'按已上报显存汇总')
    ]);
    updateList('overview-devices',rows,()=>[makeTable(['设备 / 状态','CPU','可用内存 / 总量','GPU / 可用显存','磁盘可用 / 总量','操作'],rows.map(r=>{
        const s=r.sample;
        const cpu=el('div','overview-cpu',el('strong','',resourcePercent(s?.cpu?.percent)),bar(s?.cpu?.percent,100,'CPU 占用'),small(s?.cpu?.model||'型号未知'),small(s?.cpu?.logical?s.cpu.logical+' 逻辑核':''));
        const ram=el('div','overview-ram',el('strong','',amountPair(s?.memory?.available,s?.memory?.total)),bar(s?.memory?.used,s?.memory?.total,'内存占用'),small(memoryDetail(s?.memory)));
        const gpu=el('div','overview-gpu',...(s?.gpus?.length?s.gpus.map(g=>el('div','overview-gpu-row',small(g.name),el('strong','',g.memory?.total!=null?amountPair(g.memory.available,g.memory.total):'显存未知'),bar(g.memory?.used,g.memory?.total,'显存占用'),small('GPU '+resourcePercent(g.percent)))):[small('未上报')]));
        const disks=el('div','overview-volumes',...(s?.disks?.length?s.disks.map(d=>el('div','overview-volume',el('span','overview-volume-name',d.path),bar(d.used,d.total,'磁盘占用'),small(amountPair(d.available,d.total)))):[small('未上报')]));
        const tr=el('tr','',rowCell(el('div','overview-device',button(r.name,()=>selectDevice(r.id),'text-button node-name'),small(s?.os||'系统未知'),resourceState(r))),rowCell(cpu),rowCell(ram),rowCell(gpu),rowCell(disks),rowCell(button('详情',()=>selectDevice(r.id),'text-button')));if(r.stale)tr.className='stale-row';return tr;
    }),'data-table overview-table')]);
    drawOverviewClouds();refreshCloud();
}
function drawOverviewClouds(){
    const rows=cloudData?.remotes;
    if(cloudError || !rows || !rows.length){rendered.delete('overview-clouds');$('overview-clouds').replaceChildren(el('p','missing-info quiet',cloudError || (rows ? '本机未配置 Rclone 云盘。' : '正在读取云盘信息…')));return;}
    updateList('overview-clouds',rows,()=>[makeTable(['云盘','可用 / 总容量','今日上传','今日下载','当前传输','操作'],rows.map(c=>el('tr','',rowCell(cloudName(c)),rowCell(capacityCell(c.quota,c.capacity_warning,c.capacity_stale)),rowCell(quotaCell(c,'upload','day')),rowCell(quotaCell(c,'download','day')),rowCell(el('div','speed-text',small('↑ '+speedText(c.usage.upload.speed)),small('↓ '+speedText(c.usage.download.speed)))),rowCell(button('管理',()=>{cloudSelected=c.name;activate(CLOUD);},'text-button')))),'data-table overview-cloud-table')]);
}
function renderCloud(){drawCloud();refreshCloud();}
function drawCloud(){
    show('cloud-page-error', cloudError ? (cloudData ? '读取失败，显示上次结果：' : '') + cloudError : '');
    if(!cloudData){rendered.delete('cloud-table');$('cloud-table').replaceChildren(el('p','missing-info quiet',cloudError || '正在读取云盘…'));return;}
    const rows=cloudData.remotes;
    const sum=(d)=>rows.reduce((n,c)=>n+c.usage[d].today,0),sumMonth=d=>rows.reduce((n,c)=>n+c.usage[d].bytes,0),near=rows.filter(quotaPressure).length;
    $('cloud-count').textContent=rows.length+' 个';
    updateList('cloud-summary',rows,()=>[summaryItem('今日上传',resourceBytes(sum('upload')),'各盘本月合计 '+resourceBytes(sumMonth('upload'))),summaryItem('今日下载',resourceBytes(sum('download')),'各盘本月合计 '+resourceBytes(sumMonth('download'))),summaryItem('当前上传 / 下载',speedText(totalSpeed(rows,'upload')),'下载 '+speedText(totalSpeed(rows,'download'))),summaryItem('额度接近上限',near+' / '+rows.length+' 个',near?'有云盘日/月额度已达 90%':'各盘额度正常',near?'limit-text':'')]);
    updateList('cloud-table',[rows,cloudSelected],()=>[makeTable(['云盘','存储容量（可用）','今日上传','今日下载','本月上传','本月下载','操作'],rows.map(c=>{
        const choose=button(c.name,()=>selectCloud(c.name),'text-button node-name');
        const identity=el('div','cloud-name',choose,small(quotaPressure(c)?'额度接近上限':c.usage.upload.running||c.usage.download.running?'传输中':'已配置',quotaPressure(c)?'limit-text':''));
        const tr=el('tr','',rowCell(identity),rowCell(capacityCell(c.quota,c.capacity_warning,c.capacity_stale)),rowCell(quotaCell(c,'upload','day')),rowCell(quotaCell(c,'download','day')),rowCell(quotaCell(c,'upload','month')),rowCell(quotaCell(c,'download','month')),rowCell(el('div','cloud-row-actions',button('编辑限制',()=>editCloudPolicy(c.name),'text-button'),button('打开目录',()=>openCloudStorage(c.name),'text-button'))));
        tr.dataset.selected=String(c.name===cloudSelected);tr.addEventListener('click',e=>{if(!e.target.closest('button'))selectCloud(c.name);});return tr;
    }),'data-table cloud-table')]);
    const current=rows.find(c=>c.name===cloudSelected)||rows[0];
    updateList('cloud-details',current,()=>current?[cloudDetail(current)]:[el('p','quiet','没有已配置的云盘。')]);
}
function selectCloud(name){cloudSelected=name;drawCloud();}
function openCloudStorage(name){activate(STORAGE);storageView.openLocation('remote/'+name,'');}
function formatLimit(v,rate=false){return v==null?'不限':resourceBytes(v)+(rate?'/s':'');}
function speedText(value){return Number.isFinite(value)?resourceBytes(value)+'/s':'未知';}
function totalSpeed(rows,direction){const speeds=rows.map(c=>c.usage[direction].speed);return speeds.some(s=>!Number.isFinite(s))?null:speeds.reduce((a,b)=>a+b,0);}
function cloudDetail(c){
    const detailHead=el('div','section-head',el('h3','',c.name+' · 流量详情'),el('div','actions',small('周期：'+c.policy.zone+' · '+c.policy.reset+' 重置'),button('编辑限制',()=>editCloudPolicy(c.name))));
    const limits=el('div','panel cloud-detail-card',el('h3','','额度与实时速率'),makeTable(['方向','日额度','月额度','当前 / 限速'],['upload','download'].map(d=>el('tr','',rowCell(el('strong','',d==='upload'?'上传':'下载')),rowCell(quotaCell(c,d,'day')),rowCell(quotaCell(c,d,'month')),rowCell(el('div','quota-cell',el('strong','',speedText(c.usage[d].speed)),small('上限 '+formatLimit(c.policy[d+'_rate'],true)))))),'data-table limits-table'),el('p','quiet reset-caption','日/月额度分别累计；有活动任务时显示最近采样速率。'+(c.usage.upload.uncertain||c.usage.download.uncertain?' 含不完整统计，额度为估计值。':'')+(c.legacy_unallocated?' 旧统计缺少日级时间，未计入日额度。':'')));
    const hist=c.history||[];const max=Math.max(1,...hist.flatMap(x=>[x.upload,x.download]));
    const chart=el('div','traffic-chart');
    for(const day of hist){
        const g=el('div','traffic-day');const group=el('div','traffic-bar-group');
        for(const d of ['upload','download']){const b=el('div','traffic-bar '+d);b.style.height=(day[d] > 0 ? Math.max(1,day[d]/max*100) : 0)+'%';b.title=(d==='upload'?'上传 ':'下载 ')+resourceBytes(day[d]);b.setAttribute('aria-label',day.date+' '+b.title);group.append(b);}
        g.append(group,small(day.date));chart.append(g);
    }
    const totalUp=hist.reduce((n,x)=>n+x.upload,0),totalDown=hist.reduce((n,x)=>n+x.download,0);
    const trend=el('div','panel cloud-detail-card trend-card',el('div','heading',el('h3','','近 7 日流量'),el('span','chart-legend',el('i','legend-upload'),'上传',el('i','legend-download'),'下载')),el('div','chart-summary',small('上传 '+resourceBytes(totalUp)),small('下载 '+resourceBytes(totalDown))),el('div','chart-scale',small(resourceBytes(max)),chart),el('div','history-scroll',makeTable(['日期','上传','下载'],[...hist].reverse().map(x=>el('tr','',rowCell(x.date),rowCell(resourceBytes(x.upload)),rowCell(resourceBytes(x.download)))),'data-table history-table')));
    return el('div','cloud-detail-section',detailHead,el('div','cloud-detail-grid',limits,trend));
}
function editCloudPolicy(name){
    const c=cloudData?.remotes.find(c=>c.name===name);if(!c)return;
    cloudEditing=name;$('cloud-policy-title').textContent=name+' · 传输限制';$('cloud-policy-note').textContent='当前节点 · 仅修改此云盘的传输限制；保存后用于新增任务。';
    const fields=el('div','policy-matrix');fields.append(el('div','policy-label'),el('strong','','上传'),el('strong','','下载'));
    for(const [suffix,label,factor] of [['_day_limit','日额度 (GiB)',2**30],['_limit','月额度 (GiB)',2**30],['_rate','限速 (MiB/s)',2**20]]){
        fields.append(el('span','policy-label',label));
        for(const d of ['upload','download']){const key=d+suffix,input=create('input');input.type='number';input.name=key;input.min='0';input.step='any';input.placeholder='不限';input.setAttribute('aria-label',(d==='upload'?'上传':'下载')+' '+label);input.value=c.policy[key]==null?'':String(c.policy[key]/factor);fields.append(input);}
    }
    $('cloud-policy-fields').replaceChildren(fields);$('cloud-reset-zone').value=c.policy.zone;$('cloud-reset-time').value=c.policy.reset;$('cloud-policy-error').textContent='';$('cloud-policy-dialog').showModal();
}
async function saveCloudPolicy(event){
    event.preventDefault();const form=$('cloud-policy-form'),policy={zone:$('cloud-reset-zone').value,reset:$('cloud-reset-time').value};
    for(const input of form.querySelectorAll('input[type=number]')){
        const factor=input.name.endsWith('_rate')?2**20:2**30;const value=input.value===''?null:Math.round(input.valueAsNumber*factor);
        if(value!==null&&(!Number.isSafeInteger(value)||value<(input.name.endsWith('_rate')?1:0))){$('cloud-policy-error').textContent='请输入有效的额度或正数限速，留空表示不限。';input.focus();return;}
        policy[input.name]=value;
    }
    const submit=form.querySelector('[type=submit]');submit.disabled=true;
    const remote = cloudEditing;
    try{await api({action:'storage-cloud-policy',remote,policy});$('cloud-policy-dialog').close();cloudFetched=0;await refreshCloud(true);}catch(e){$('cloud-policy-error').textContent=e.message;}finally{submit.disabled=false;}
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
    }
    $('device-title').textContent = name;
    $('device-crumb').textContent = name;
    updateList('device-icon', 'computer', () => [consoleIcon('computer')]);
    $('connection-details').hidden = !deviceDetails;
    $('device-detail-layout').classList.toggle('no-details', !deviceDetails);
    const sample = isLocal ? snapshot.local_resources : peer?.result?.resources || peer?.last_resources;
    $('device-platform').textContent = [isLocal ? '当前设备' : '共享设备', sample?.os || platform(source?.platform), sample?.arch].filter(Boolean).join(' · ');
    const state = isLocal ? {
        label: snapshot.busy ? '正在更新接入' : local.running ? '接入已启用' : '接入未启用',
        tone: local.running && !snapshot.busy ? 'good' : 'warn',
        hint: snapshot.message || (local.running ? '' : '可在本机连接设置中启用接入。')
    } : peer ? peerState(peer) : {
        label: '未在本机配对', tone: 'none', hint: '能力来自共享目录。要从本机操作此设备，请先配对。'
    };
    badge('device-status', state);
    show('device-message', state.hint);
    $('device-message').className = 'notice device-message' + (state.tone === 'error' ? ' error' : state.tone === 'warn' ? ' warn' : '');
    const facts = isLocal ? [
        ['节点版本', local.version],
        ['接入状态', local.running ? '接入已启用' : '接入未启用'],
        ['SSH 端口', local.ssh_port == null ? '—' : String(local.ssh_port)],
        ['设备 ID', snapshot.directory_self || local.endpoint || '启用接入后显示', true]
    ] : peer ? peerFacts(peer) : [['设备 ID', layout.selected, true], ['配对状态', '未在本机配对']];
    updateList('device-facts', facts, () => facts.map(fact));
    renderResources();

    const offers = Array.isArray(source?.capabilities) ? source.capabilities.filter(id => Object.hasOwn(capabilityNames, id)) : [];
    const boundConsole = legacyClaude(peer);
    const nativeConsole = source?.capabilities?.includes('agent.claude-code.console');
    const consoleAvailable = boundConsole || nativeConsole;
    const nativeHistory = source?.capabilities?.includes('agent.claude-code.history');
    if (consoleAvailable && !offers.includes('agent.claude-code')) offers.push('agent.claude-code');
    const sessions = source?.capabilities?.includes('terminal.sessions');
    const codexDelegate = source?.capabilities?.includes('agent.codex.delegate');
    const canOperate = isLocal || Boolean(peer);
    $('manage-device').disabled = !isLocal && !(peer?.result?.node || peer?.last_node)?.capabilities?.includes('node.management.v1');
    const ssh = source?.capabilities?.includes('terminal.ssh');
    updateList('capabilities', [layout.selected, name, offers, nativeConsole, nativeHistory, boundConsole, sessions, codexDelegate, canOperate, ssh, Boolean(operation)], () => {
        const rows = [];
        if (sessions) {
            const manage = canOperate ? button('管理会话', () => openTab('sessions', peer || {endpoint: LOCAL, name}),'primary') : null;
            rows.push(capability('终端会话', '新建或接回这台设备上的终端。关闭终端窗口后，会话继续运行。', manage));
        }
        if (peer) {
            const open = button('打开终端', () => openTerminal(peer), 'primary');
            open.disabled = Boolean(operation);
            rows.push(capability('SSH 终端', '在本机打开系统终端，命令在 ' + name + ' 上运行。', open));
        } else if (ssh) {
            rows.push(capability('SSH 终端', '允许已授权的设备连接。'));
        }
        for (const id of offers) {
            if (id === 'agent.claude-code' && consoleAvailable) {
                const detail = nativeHistory ? '使用 ' + name + ' 上的项目目录和 Claude Code 历史。' : nativeConsole ? '新建或继续此设备上由织域管理的会话。' : '继续已有项目、会话和文件同步。';
                rows.push(capability('Claude Code', detail, canOperate ? claudeLink(peer, isLocal) : null));
            } else if (id === 'agent.codex' && codexDelegate) {
                rows.push(capability('Codex', '支持接收派单，使用该设备上的 Codex 登录、配置和工作目录。'));
            } else {
                rows.push(capability(capabilityNames[id], '由 ' + name + ' 提供。'));
            }
        }
        if (boundConsole && nativeConsole) rows.push(capability('项目同步', '管理本机与云端的文件和 Git 同步。', syncConsoleLink()));
        if (!canOperate) rows.push(button('在本机配对', () => showPair(null, source.id)));
        $('capability-count').textContent = rows.filter(row => row.className === 'capability').length + ' 项';
        return rows.length ? rows : [create('p', '暂无可用能力', 'quiet')];
    });
}

function renderSettings() {
    const local = snapshot.local;
    renderSettingNavigation();
    renderUpdates();
    $('settings-status').hidden = settingCategory !== 'ssh';
    badge('settings-status', {label: local.running ? '接入已启用' : '接入未启用', tone: local.running ? 'good' : 'none'});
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
    $('local-key').value = local.ssh_public_key || '';
    $('local-key').placeholder = '启用接入或首次探测对端后显示';
    $('copy-key').disabled = !local.ssh_public_key;
    $('copy-invitation').disabled = !endpointPattern.test(localId) || !sshAccountPattern.test(local.ssh_account || '') || !local.ssh_public_key;
    $('local-connection-status').textContent = snapshot.message || (local.running ? '接入已启用' : '接入未启用');
    $('enable').hidden = Boolean(local.running);
    $('disable').hidden = !local.running;
    $('enable').disabled = snapshot.busy || local.running || !!operation;
    $('disable').disabled = snapshot.busy || !local.running || !!operation;
    $('local-port').disabled = snapshot.busy || local.running;
    for (const id of ['settings-pair', 'save-name', 'agent-settings', 'detect-claude']) $(id).disabled = !!operation;
    $('mcp-address').value = location.origin + '/mcp';
    const skills = (snapshot.agent_skills || []).map(id => capabilityNames['agent.' + id]).filter(Boolean);
    $('agent-skill-status').textContent = skills.length ? '已安装到 ' + skills.join('、') : '未安装';
    $('claude-discovery-status').textContent = snapshot.claude_discovery?.label || '尚未报告检测状态';
    $('claude-discovery-message').textContent = snapshot.claude_discovery?.message || '';
    const consoleAvailable = canOpenClaude(null, true);
    $('settings-claude-console-note').textContent = consoleAvailable ? '打开独立的 Claude Code 节点控制台。'
        : '当前设备尚未公布 Claude Code 控制台能力，请检查 CLI 和登录状态后重新检测。';
    updateList('settings-claude-action', [consoleAvailable, local.name, Boolean(operation)], () => {
        const open = claudeLink(null, true);
        open.disabled = !consoleAvailable || Boolean(operation);
        return [decorateButton(open, 'external')];
    });
    const previous = findPeer(snapshot.workbench_endpoint);
    updateList('legacy-console', [legacyClaude(previous), previous && peerName(previous)], () => {
        if (!legacyClaude(previous)) return [];
        return [capability('已绑定的同步协作台', peerName(previous), syncConsoleLink())];
    });
    const pairs = snapshot.peers.map(peer => ({peer, name: peerName(peer), state: peerState(peer)}));
    updateList('pairs', [pairs, !!operation], () => {
        if (!pairs.length) return [create('p', '本机尚未配对其他设备。', 'quiet empty')];
        const table = create('div', '', 'pair-table');
        const head = create('div', '', 'pair-table-head');
        head.append(...['设备', 'SSH 账号', '连接状态', '操作'].map(label => create('span', label)));
        table.append(head);
        for (const {peer, name, state} of pairs) {
            const row = create('div', '', 'pair-row');
            const identity = create('div', '', 'pair-name');
            const label = create('div', '', 'pair-name-text');
            label.append(create('strong', name));
            if (peer.name && peer.name !== name) label.append(create('small', '备注：' + peer.name));
            identity.append(consoleIcon('computer'), label);
            identity.title = peer.endpoint;
            const account = create('span', peer.ssh_user || '—', 'mono pair-account');
            const status = create('div', '', 'pair-state');
            const marker = create('span', state.label, 'badge');
            marker.dataset.tone = state.tone;
            status.append(marker);
            if (peer.error) status.append(create('p', peer.error, 'quiet pair-error'));
            const actions = create('div', '', 'actions pair-actions');
            const controls = [
                button('打开终端', () => openTerminal(peer)),
                button('探测', () => perform({action:'check', endpoint:peer.endpoint})),
                button('编辑', () => showPair(peer)),
                button('取消配对', () => perform({action:'forget', endpoint:peer.endpoint},
                    () => show('operation-message', '已取消本机配对。共享设备记录仍保留。')), 'danger')
            ];
            for (const control of controls) control.disabled = peer.checking || !!operation;
            actions.append(...controls);
            row.append(identity, account, status, actions);
            table.append(row);
        }
        return [table];
    });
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
            show('operation-message', `${capabilityNames['agent.' + agent]} 的 Skill 已安装。打开新会话即可使用。`);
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
    $('work-launch-card').hidden = tab.kind !== 'terminal';
    const local = tab.endpoint === LOCAL;
    const peer = findPeer(tab.endpoint);
    const name = local ? snapshot.local.name || '本机' : peer ? peerName(peer) : tab.label || tab.endpoint.slice(0, 12);
    $('work-title').textContent = name + ' · ' + workKinds[tab.kind];
    $('work-crumb').textContent = name + ' › ' + workKinds[tab.kind];
    updateList('work-icon', tab.kind, () => [consoleIcon(tab.kind === 'claude' ? 'code' : 'terminal')]);
    $('work-platform').textContent = ['执行设备 ' + name, platform(local ? snapshot.local.platform : peer?.result?.node?.platform)].filter(Boolean).join(' · ');
    badge('work-status', local ? {label:'本机',tone:'good'} : peer ? peerState(peer) : {label: '设备不在列表', tone: 'warn'});
    const key = keyFor(tab);
    const session = terminalResults.get(key);
    const boundConsole = tab.kind === 'claude' && legacyClaude(peer);
    const nativeConsole = boundConsole && peer.result?.node?.capabilities?.includes('agent.claude-code.console');
    let message = '已恢复工作区。重新打开时会新建一个 SSH 连接。';
    if (!peer && !local) message = '这台设备已不在配对列表。重新添加设备后可继续使用。';
    else if (tab.kind === 'claude') {
        if (boundConsole && !nativeConsole) message = '继续已有项目、会话和文件同步。';
        else message = canOpenClaude(peer,local) ? '使用 ' + name + ' 上的项目目录和 Claude Code 会话。' : '这台设备还没有公布 Claude Code 工作区。';
    } else if (session?.phase === 'opening') {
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
    const command = tab.kind === 'terminal' && peer ? session?.command || peer.result?.ssh_command || '' : '';
    $('work-command-panel').hidden = tab.kind !== 'terminal';
    if ($('work-command').value !== command) $('work-command').value = command;
    $('copy-command').disabled = !command;
    $('work-command-note').textContent = command ? '无法自动打开窗口时，可在本机终端运行此命令。'
        : '尚未取得连接命令，请先探测连接或打开系统终端。';
    const executable = tab.kind === 'terminal' ? Boolean(peer) : canOpenClaude(peer,local);
    $('work-terminal-open').disabled = !executable || Boolean(operation);
    if (tab.kind === 'terminal') updateList('work-launch-icon', 'terminal', () => [consoleIcon('terminal')]);
    updateList('work-actions', [key, executable, boundConsole, nativeConsole, Boolean(operation), Boolean(command)], () => {
        if (tab.kind === 'claude') {
            if (!executable) return [];
            return nativeConsole ? [claudeLink(peer,local), syncConsoleLink()] : [claudeLink(peer,local)];
        }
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
    function endSession(id) {
        if (window.confirm('结束终端 ' + id.slice(0, 8) + '？其中正在运行的程序会退出。')) changeTerminalSession(tab, 'close', id);
    }
    function selectSessionRow(id) {
        selectedSessions.set(key, id);
        renderTerminalSessions(tab);
    }
    updateList('work-actions', [key, Boolean(supported), busy, selected], () => {
        if (!supported) return [];
        const add = toolButton('新建终端','plus', () => changeTerminalSession(tab, 'new'));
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
    if (supported && !current && !busy) queueMicrotask(() => {
        if (layout.active === key && !operation && !sessionPanels.has(key)) changeTerminalSession(tab, 'list');
    });
}

function changeTerminalSession(tab, action, id) {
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
    perform({action: `terminal-${action}`, endpoint: tab.endpoint, session_id: id}, result => {
        if (sessionPanels.get(key) !== state) return;
        state.message = '';
        if (action === 'list') {
            state.listLoading = false;
            state.items = result.sessions;
        }
        if (action === 'new') {
            state.items = [result.session, ...(state.items || [])];
            queueMicrotask(() => changeTerminalSession(tab, 'attach', result.session.id));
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

function render() {
    if (exitStatus) {
        $('node-workspace').hidden = true;
        $('exit-view').hidden = false;
        show('exit-status', exitStatus === 'stopped' ? '织域已退出。重新打开 Wevia 即可启动。' : '正在退出织域…');
        return;
    }
    renderTabs();
    if (!snapshot) return;
    const local = snapshot.local;
    if (!layout.selected || (layout.selected !== LOCAL && !sharedDevice(layout.selected))) layout.selected = LOCAL;
    renderSidebar();
    $('current-device').textContent = '当前设备 ' + (local.name || '本机');
    const online = snapshot.peers.filter(peer => fresh(peer) && peer.result?.node).length;
    $('summary').textContent = (devices.size + (devices.has(snapshot.directory_self) ? 0 : 1))
        + ' 台设备 · 本机可连接 ' + online + ' 台';
    const tab = layout.tabs.find(item => keyFor(item) === layout.active);
    const storage = layout.active === STORAGE;
    const settings = layout.active === SETTINGS;
    const overview = layout.active === OVERVIEW, cloud = layout.active === CLOUD;
    const full = overview || cloud;
    const peer = findPeer(layout.selected);
    $('node-toolbar').hidden = $('workspace-content').hidden = $('node-footer').hidden = storage;
    $('device-tools').hidden = storage || settings || full || !!tab;
    $('overview-tools').hidden = !overview;
    $('cloud-tools').hidden = !cloud;
    $('settings-tools').hidden = !settings;
    $('work-actions').hidden = !tab;
    $('devices').hidden = settings;
    $('settings-nav').hidden = !settings;
    $('workspace-content').className = 'workspace-content' + (railClosed || full ? ' rail-closed' : '');
    $('node-rail-toggle').hidden = full;
    $('node-rail-toggle').setAttribute('aria-pressed', String(!railClosed));
    $('node-details-toggle').hidden = storage || settings || full || !!tab;
    $('node-details-toggle').setAttribute('aria-pressed', String(deviceDetails));
    $('rail-note').textContent = settings ? '这些设置仅作用于当前设备。' :
        '共享目录中的设备不等于已获得访问权限。实际操作使用本机配对和目标设备授权。';
    $('footer-context').textContent = tab ? workKinds[tab.kind] : settings ? '当前设备 ' + (local.name || '本机') : overview ? '资源总览' : cloud ? '云盘管理' : '设备';
    $('footer-version').textContent = local.version ? 'Wevia ' + local.version : '';
    $('add-peer').disabled = Boolean(operation);
    $('refresh').disabled = Boolean(operation);
    $('edit-peer').disabled = !peer || peer.checking || Boolean(operation);
    const canRetire = layout.selected !== LOCAL && (Boolean(peer) || (snapshot.directory || []).some(row=>row.id===layout.selected));
    $('retire-peer').disabled = !canRetire || Boolean(operation);
    $('replace-peer').disabled = !canRetire || Boolean(operation) || !snapshot.peers.some(p=>p.endpoint!==layout.selected && !p.directory_retired && fresh(p) && p.result?.node && !p.checking);
    $('settings-view').hidden = layout.active !== SETTINGS;
    $('storage-view').hidden = layout.active !== STORAGE;
    $('device-view').hidden = layout.active !== DEVICE;
    $('overview-view').hidden = !overview;
    $('cloud-view').hidden = !cloud;
    $('work-view').hidden = !tab;
    if (tab) renderWork(tab);
    else if (layout.active === SETTINGS) renderSettings();
    else if (layout.active === STORAGE) { storageView.show(); refreshCloud(); }
    else if (overview) renderOverview();
    else if (cloud) renderCloud();
    else renderDevice();
}

async function api(payload) {
    const response = await fetch('/api/nodes', payload ? {
        method: 'POST',
        headers: {'Content-Type': 'application/json', 'X-Workbench-Node': snapshot.csrf},
        body: JSON.stringify(payload)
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
            if (data.storage_status) storageView.receiveStatus(data.storage_status);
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
    if (changes.peers || changes.storage_devices || changes.directory || changes.local || !snapshot) {
        clearChangedConnections(snapshot, value);
        devices = indexDevices(value);
        storageView.sync(value);
    }
    snapshot = value;
    updateInProgress = ['checking', 'downloading', 'switching'].includes(value.update?.phase);
    nextRead = Date.now() + (value.busy || updateInProgress || value.peers.some(peer => peer.checking) ? 1500 : 8000);
    show('api-error', '');
    $('summary').dataset.tone = 'good';
    if (changes.management_jobs) document.dispatchEvent(new Event('wevia-management-jobs'));
    if (changes.local || changes.peers || changes.directory || changes.update || changes.busy !== undefined ||
            changes.claude_discovery || changes.agent_skills || changes.custom_name !== undefined || changes.message !== undefined) {
        render();
    } else if (changes.local_resources) {
        if (layout.active === OVERVIEW) renderOverview();
        else if (layout.active === DEVICE) renderResources();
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
        nextRead = Date.now() + (updateInProgress ? 1500 : 8000);
        $('summary').dataset.tone = 'error';
        show('api-error', updateInProgress ? '更新正在重启织域节点，正在重新连接…'
            : '无法读取本机节点服务。请确认节点程序已启动，页面会自动重试。');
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
        if (error.status === 403) await load();
        if (failed) failed(error.message);
        else show('api-error', error.message);
    } finally {
        operation = '';
        render();
    }
}

function openTerminal(peer) {
    if (operation) return;
    const key = openTab('terminal', peer);
    const pending = {phase: 'opening'};
    terminalResults.set(key, pending);
    perform({action: 'terminal', endpoint: peer.endpoint}, result => {
        if (terminalResults.get(key) !== pending) return;
        terminalResults.set(key, {
            phase: result.launched ? 'launched' : 'manual', message: result.message, command: result.ssh_command
        });
    }, message => {
        if (terminalResults.get(key) === pending) terminalResults.set(key, {phase: 'failed', message});
    });
}

function showPair(peer, endpoint = '') {
    $('pair-title').textContent = peer ? '编辑设备' : '添加设备';
    $('peer-endpoint').value = peer?.endpoint || endpoint;
    $('peer-endpoint').readOnly = Boolean(peer || endpoint);
    $('peer-name').value = peer?.name || '';
    $('peer-user').value = peer?.ssh_user || '';
    $('pair-error').textContent = '';
    $('peer-invitation').value = '';
    $('peer-invitation').disabled = false;
    $('read-invitation').disabled = false;
    clearInvitation();
    $('pair-dialog').showModal();
}

for (const [id,icon] of [['add-peer','plus'],['refresh','refresh'],['edit-peer','edit'],['device-settings','settings'],
    ['back-device','back'],['exit-node','power'],['node-rail-toggle','sidebar'],['node-details-toggle','details'],
    ['copy-key','copy'],['copy-local-id','copy']]) decorateButton($(id), icon);
$('overview-refresh').addEventListener('click',()=>{perform({action:'refresh-resources'});refreshCloud(true);});
$('overview-devices-link').addEventListener('click',()=>activate(DEVICE));
$('overview-cloud').addEventListener('click',()=>activate(CLOUD));
$('cloud-refresh').addEventListener('click',()=>refreshCloud(true));
$('cloud-back-storage').addEventListener('click',()=>activate(STORAGE));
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
$('back-device').addEventListener('click', () => activate(DEVICE));
$('edit-peer').addEventListener('click', () => { const peer = findPeer(layout.selected); if (peer) showPair(peer); });
$('copy-key').addEventListener('click', () => copyValue($('local-key').value, $('local-key')));
$('copy-invitation').addEventListener('click', () => {
    const local = snapshot.local;
    const input=$('local-invitation');
    input.hidden=false;
    input.value=JSON.stringify({type:'wevia-invitation-v1', endpoint:snapshot.directory_self || local.endpoint,
        ssh_user:local.ssh_account, name:local.name, public_key:local.ssh_public_key});
    copyValue(input.value,input);
});
function parseInvitation(text) {
    if (typeof text !== 'string' || text.length > 4096) throw new Error('邀请格式无效。');
    const invite = JSON.parse(text);
    if (!invite || invite.type !== 'wevia-invitation-v1' || typeof invite.endpoint !== 'string' || !endpointPattern.test(invite.endpoint)
        || typeof invite.ssh_user !== 'string' || !sshAccountPattern.test(invite.ssh_user)
        || typeof invite.public_key !== 'string' || !/^ssh-ed25519 [A-Za-z0-9+/]{68}(?: [^\r\n]*)?$/.test(invite.public_key))
        throw new Error('邀请格式无效。');
    const key = invite.public_key.split(' ')[1];
    const raw = atob(key);
    if (raw.length !== 51 || !raw.startsWith('\0\0\0\x0bssh-ed25519\0\0\0\x20'))
        throw new Error('邀请公钥无效。');
    return {endpoint:invite.endpoint.toLowerCase(),ssh_user:invite.ssh_user,
        name:typeof invite.name==='string' && !/[\x00-\x1f\x7f]/.test(invite.name)?Array.from(invite.name.trim()).slice(0,80).join(''):'',
        public_key:'ssh-ed25519 '+key};
}
function clearInvitation() {
    importedInvitation = null;
    $('authorize-invitation').disabled = $('copy-invitation-key').disabled = true;
    $('invitation-key').textContent = '';
}
$('peer-invitation').addEventListener('input',clearInvitation);
for (const id of ['peer-endpoint','peer-user']) $(id).addEventListener('input',()=>{
    if (importedInvitation && ($('peer-endpoint').value.trim().toLowerCase()!==importedInvitation.endpoint
        || $('peer-user').value.trim()!==importedInvitation.ssh_user)) clearInvitation();
});
$('read-invitation').addEventListener('click', () => {
    try {
        const invite = parseInvitation($('peer-invitation').value);
        if (invite.endpoint === (snapshot.directory_self || snapshot.local.endpoint)) throw new Error('这是本机邀请。');
        if ($('peer-endpoint').readOnly && invite.endpoint!==$('peer-endpoint').value.toLowerCase())
            throw new Error('邀请与当前选中的设备 ID 不一致。');
        $('peer-endpoint').value = invite.endpoint;
        $('peer-user').value = invite.ssh_user;
        if (!$('peer-name').value.trim()) $('peer-name').value = invite.name;
        importedInvitation=invite;
        $('authorize-invitation').disabled=$('copy-invitation-key').disabled=false;
        $('invitation-key').textContent = '对端登录公钥（请核对身份）：' + invite.public_key;
        $('pair-error').textContent = '';
    } catch (error) {
        clearInvitation();
        $('pair-error').textContent = error.message;
    }
});
$('copy-invitation-key').addEventListener('click',()=>{if(importedInvitation)copyValue(importedInvitation.public_key);});
$('authorize-invitation').addEventListener('click',()=> {
    const invite=importedInvitation;
    if (!invite || operation || !confirm('允许此邀请中的公钥登录本机 SSH 账户？请先核对对端设备身份。')) return;
    const stillSelected=()=>importedInvitation===invite && $('pair-dialog').open;
    const authorize=shared_admin=>perform({action:'authorize-peer-key',endpoint:invite.endpoint,public_key:invite.public_key,shared_admin},
        result=>{
            if (!stillSelected()) return;
            if (result.requires_shared_admin) {
                if (confirm('Windows 默认管理员公钥文件由管理员账户共享。确认将此公钥授权到共享管理员公钥文件？'))
                    queueMicrotask(()=>{if(stillSelected())authorize(true);});
                return;
            }
            $('pair-error').textContent='';
            $('invitation-key').textContent=(result.added?'已写入公钥：':'公钥已存在：')+result.path+'；请以对端实际 SSH 探测结果为准。';
        },
        message=>{if(stillSelected())$('pair-error').textContent=message;});
    authorize(false);
});
$('retire-peer').addEventListener('click', () => {
    const endpoint = layout.selected;
    if (confirm('退役此设备？本机配对将解除，退役记录会随共享目录传播；其他节点的 SSH 授权不自动撤销。')) {
        perform({action:'retire', endpoint, connection:findPeer(endpoint)?.connection ?? null}, () => {selectDevice(LOCAL); show('operation-message','设备已退役。');});
    }
});
$('replace-peer').addEventListener('click', () => {
    const endpoint = layout.selected;
    const candidates = snapshot.peers.filter(p=>p.endpoint!==endpoint && !p.directory_retired && fresh(p) && p.result?.node && !p.checking);
    if (!candidates.length) return;
    const choice = prompt('选择已独立配对并探测成功的接替设备（输入编号）：\n' + candidates.map((p,i)=>(i+1)+'. '+peerName(p)+' · '+p.endpoint.slice(0,12)).join('\n'));
    if (choice === null) return;
    const selected = candidates[Number(choice)-1];
    if (!selected || !/^\d+$/.test(choice.trim())) {show('operation-message','无效的设备编号。');return;}
    if (confirm('将旧设备退役，由 '+peerName(selected)+' 接替？不继承旧 SSH 授权。')) {
        perform({action:'replace', endpoint, connection:findPeer(endpoint)?.connection ?? null, replacement:selected.endpoint, replacement_connection:selected.connection},()=>{selectDevice(selected.endpoint);show('operation-message','设备身份已接替。');});
    }
});
$('copy-local-id').addEventListener('click', () => copyValue(snapshot.directory_self || snapshot.local.endpoint));
$('add-peer').addEventListener('click', () => showPair());
$('launcher-register').addEventListener('click', () => {
    const path = prompt('填写原安装目录中用于双击的 Wevia.exe 或 wevia 的完整路径：',snapshot.launcher_update?.path || '');
    if (path?.trim()) perform({action:'launcher-register',path:path.trim()});
});
$('launcher-refresh').addEventListener('click', () => perform({action:'launcher-refresh'}));
$('wevia-update-check').addEventListener('click', () => perform({action:'update-check'}, () => { nextRead = 0; }));
$('wevia-update-install').addEventListener('click', () => {
    const version = snapshot.update?.latest;
    if (version) {
        perform({action:'update-install', version}, () => { nextRead = 0; });
    }
});
$('settings-pair').addEventListener('click', () => showPair());
$('exit-node').addEventListener('click', () => perform({action: 'exit-node'}));
$('exit-node-service').addEventListener('click', () => $('exit-node').click());
$('work-terminal-open').addEventListener('click', () => {
    const tab = layout.tabs.find(item => keyFor(item) === layout.active);
    const peer = tab?.kind === 'terminal' && findPeer(tab.endpoint);
    if (peer) openTerminal(peer);
});
$('agent-settings').addEventListener('click', showAgentDialog);
$('detect-claude').addEventListener('click', () => perform({action: 'detect-claude'}));
$('name-form').addEventListener('submit', event => {
    event.preventDefault();
    perform({action:'rename-node', name:$('node-name').value}, () => show('operation-message', '设备名称已保存。'));
});
$('copy-mcp').addEventListener('click', async () => {
    const input = $('mcp-address');
    try { await navigator.clipboard.writeText(input.value); }
    catch { input.focus(); input.select(); }
});
$('pair-close').addEventListener('click', () => $('pair-dialog').close());
$('pair-dialog').addEventListener('close',clearInvitation);
$('pair-form').addEventListener('submit', async event => {
    event.preventDefault();
    if (operation) return;
    const payload = {action: 'save', endpoint: $('peer-endpoint').value.trim().toLowerCase(),
        name: $('peer-name').value.trim(), ssh_user: $('peer-user').value.trim()};
    $('pair-save').disabled = true;
    $('pair-error').textContent = '';
    await perform(payload, () => {
        $('pair-dialog').close();
        if (layout.active !== SETTINGS) selectDevice(payload.endpoint);
        show('operation-message', '设备已保存，正在探测 SSH 连接。');
    }, message => { $('pair-error').textContent = message; });
    $('pair-save').disabled = false;
});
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
    if (!panelLive && Date.now() >= nextRead) await load();
    startPanelEvents();
    if (snapshot && !operation && !exitStatus && !updateInProgress && Date.now() >= nextCheck) {
        nextCheck = Date.now() + 60000;
        try { await api({action: 'refresh'}); } catch {}
    }
}
document.addEventListener('visibilitychange', () => {
    if (document.hidden) stopPanelEvents();
    else {
        nextRead = 0;
        update();
    }
});
setInterval(update, 2000);
render();
update();

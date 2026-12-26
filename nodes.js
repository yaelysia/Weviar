'use strict';

const $ = id => document.getElementById(id);
const STORE = 'workbench.console.v1';
const HOME = 'home', DEVICE = 'devices', AGENTS = 'agents', STORAGE = 'storage', PROJECTS = 'projects', MESSAGES = 'messages', SETTINGS = 'settings';
const LOCAL = 'local';
const endpointPattern = /^[a-f0-9]{64}$/i;
// 标识、名称、地址前缀、视图。
const pages = [
    [HOME, '中控', '', 'home-view'], [DEVICE, '设备', 'devices', 'device-view'], [AGENTS, '会话', 'sessions', 'agents-view'],
    [STORAGE, '文件', 'files', 'storage-view'], [PROJECTS, '项目', 'projects', 'project-view'],
    [MESSAGES, '消息', 'messages', 'messages-view'], [SETTINGS, '设置', 'settings', 'settings-view']
];
const deviceTabs = [['overview', '概览'], ['terminal', '终端'], ['care', '维护'], ['settings', '设置']];
const settingPages = [['members', '织域成员'], ['ai', '中控 AI'], ['look', '外观与输入']];
const platform = value => ({windows: 'Windows', linux: 'Linux', darwin: 'macOS', android: 'Android'}[value] || '');
const route = value => ({direct: '直连', relay: '经中继', member_relay: '经成员设备中转', proxy: '经代理中继'}[value] || '');
const time = value => WeviarUI.when(value) || '没有记录';
const recent = stamp => {
    const age = Date.now() - Date.parse(stamp);
    return age >= 0 && age < 120000;
};
const fresh = peer => recent(peer?.last_checked);
const channelNames = {management:'管理', storage:'文件', messages:'消息', control:'手机控制', probe:'检查'};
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
let choosingTerminal = false;
let shownSetting = '';
const rendered = new Map();
const terminalResults = new Map();
const sessionPanels = new Map();

/* 地址。每个页面和页签都有自己的地址，页面内部的位置（文件夹、会话、项目）记在 trails 里。 */
const trails = {};
let arrival = '';

function readLayout() {
    const state = {active: HOME, all: true, selected: '', tab: 'overview', part: '', setting: 'members', run: ''};
    try {
        const saved = JSON.parse(localStorage.getItem(STORE));
        if (typeof saved?.selected === 'string') state.selected = saved.selected;
    } catch { /* 没有保存过。 */ }
    return state;
}

const layout = readLayout();

function saveLayout() {
    try { localStorage.setItem(STORE, JSON.stringify({selected: layout.selected})); } catch { /* 隐私模式下不保存。 */ }
}

function readAddress(hash) {
    const [head, ...rest] = String(hash || '').replace(/^#?\/?/, '').split('/').map(part => {
        try { return decodeURIComponent(part); } catch { return part; }
    });
    const page = pages.find(([key, , path]) => key !== HOME && path === head)?.[0] || HOME;
    layout.active = page;
    arrival = '';
    if (page === HOME) layout.run = head === 'run' ? rest[0] || '' : '';
    else if (page === DEVICE) {
        layout.all = !rest[0];
        if (rest[0]) layout.selected = rest[0];
        layout.tab = deviceTabs.some(([key]) => key === rest[1]) ? rest[1] : 'overview';
        layout.part = rest[2] || '';
    } else if (page === SETTINGS) layout.setting = rest[0] || 'members';
    else if (rest.some(Boolean)) {
        trails[page] = rest;
        arrival = page;
    }
}

function address() {
    const {active, all, selected, tab, part, setting, run} = layout;
    const parts = active === HOME ? (run ? ['run', run] : [])
        : active === DEVICE ? ['devices', ...(all ? [] : [selected, ...(tab === 'overview' ? [] : [tab, part])])]
        : active === SETTINGS ? ['settings', setting]
        : [pages.find(([key]) => key === active)[2], ...(trails[active] || [])];
    return '#/' + parts.filter((part, i) => part || i < parts.length - 1).map(encodeURIComponent).join('/');
}

function syncAddress(replace = false) {
    if (typeof history === 'undefined') return;
    const next = address();
    if (next !== (location.hash || '#/')) history[replace ? 'replaceState' : 'pushState'](null, '', next);
}

// 页面内部换了位置时调用，例如打开另一个文件夹。
function trail(page, parts, replace = false) {
    trails[page] = parts;
    if (layout.active === page) syncAddress(replace);
}

function move(patch, replace = false) {
    Object.assign(layout, patch);
    saveLayout();
    syncAddress(replace);
    render();
}

function visit(hash) {
    readAddress(hash);
    saveLayout();
    syncAddress();
    render();
}

function activate(key) {
    move({active: key, ...(key === HOME ? {run: ''} : key === DEVICE ? {all: true} : {})});
}

function selectDevice(endpoint, tab = 'overview', part = '') {
    move({active: DEVICE, all: false, selected: endpoint, tab, part});
}

/* 元素 */
function create(tag, text, className) {
    const element = document.createElement(tag);
    if (text) element.textContent = text;
    if (className) element.className = className;
    return element;
}

function el(tag, cls, ...children) {
    const node = create(tag, '', cls);
    node.append(...children.filter(child => child != null && child !== false));
    return node;
}
const txt = (value, cls = '') => create('span', String(value), cls);
const small = (value, cls = '') => create('small', String(value), cls);
const rowCell = (value, cls = '') => el('td', cls, value);
function makeTable(headers, rows, cls = 'data-table') {
    return el('table', cls, el('thead', '', el('tr', '', ...headers.map(header => el('th', '', header)))), el('tbody', '', ...rows));
}

function show(id, message, tone = 'good') {
    if (id === 'operation-message') {
        if (message) WeviarUI.toast(message, tone);
        return;
    }
    setText(id, message || '');
    $(id).hidden = !message;
}

function setText(id, value) {
    if ($(id).textContent !== value) $(id).textContent = value;
}

function setCurrent(node, on) {
    if (on) node.setAttribute('aria-current', 'page');
    else node.removeAttribute('aria-current');
}

// 内容没变就不重画。重画后把焦点还给同一项。
function updateList(id, values, build) {
    const stamp = JSON.stringify(values);
    if (rendered.get(id) === stamp) return;
    const root = $(id), held = root.contains?.(document.activeElement) ? document.activeElement : null;
    const key = held?.id ? '#' + CSS.escape(held.id) : held?.dataset?.key ? '[data-key="' + CSS.escape(held.dataset.key) + '"]' : '';
    root.replaceChildren(...build().filter(Boolean));
    rendered.set(id, stamp);
    if (key) root.querySelector(key)?.focus({preventScroll: true});
}

function button(label, callback, className = '') {
    const element = create('button', label, className);
    element.type = 'button';
    element.addEventListener('click', callback);
    return element;
}
const btn = (label, callback, kind = '') => button(label, callback, ('btn ' + kind).trim());

function link(href, cls, ...children) {
    const node = el('a', cls, ...children);
    node.href = href;
    return node;
}

const resourceBytes = value => WeviarUI.size(value);
const speedText = value => WeviarUI.rate(value) || '未知';

async function copyValue(value, fallback) {
    if (!value) return;
    try {
        await navigator.clipboard.writeText(value);
        show('operation-message', '已复制');
    } catch {
        if (fallback) { fallback.focus(); fallback.select(); }
        show('operation-message', '浏览器不允许写入剪贴板，请手动复制。', 'warn');
    }
}

/* 设备。成员名册决定有哪些设备，目录和检查结果只补充资料。 */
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
    }
    if (stale.size && typeof CustomEvent === 'function') {
        document.dispatchEvent(new CustomEvent('wevia-connections-invalidated', {detail: stale}));
    }
}

function peerName(peer) {
    return sharedDevice(peer.endpoint)?.name || peer.result?.node?.name || peer.name || peer.endpoint.slice(0, 12);
}

const selfId = () => snapshot.directory_self || snapshot.local.endpoint;
const colorKey = id => id === LOCAL ? selfId() || LOCAL : id;
const deviceName = id => id === LOCAL ? snapshot.local.name || '本机' : sharedDevice(id)?.name || findPeer(id)?.name || String(id).slice(0, 12);
const deviceTag = id => WeviarUI.dev(colorKey(id), deviceName(id));
const storageSource = id => snapshot.storage_devices?.find(source => source.id === (id === LOCAL ? LOCAL : 'peer/' + id));

// 本机在前，其余按名称。设备列表、对比表、织图和各处的选择都用这个顺序。
function deviceRows() {
    const self = selfId();
    return [{id: LOCAL, name: snapshot.local.name || '本机', local: true},
        ...[...devices.values()].filter(device => !device.local && device.id !== self)
            .sort((a, b) => a.name.localeCompare(b.name, 'zh-CN') || a.id.localeCompare(b.id))];
}

function isPhone(peer, device) {
    const node = peer?.result?.node || peer?.last_node;
    if (node?.capabilities?.includes('android.screen.inspect')) return true;
    if (!peer?.ssh_user && !device?.ssh_user && (peer?.native_access || device?.native)) return true;
    const os = node?.platform || device?.platform;
    return os === 'android';
}

function peerState(peer) {
    const phone = isPhone(peer, sharedDevice(peer.endpoint));
    if ((fresh(peer) && peer.result?.node) || confirmed(peer)) return {label: '在线', tone: 'good', hint: ''};
    if (peer.checking) return {label: '连接中', tone: 'busy', hint: ''};
    if (!peer.last_checked) return {label: '未确认', tone: 'none', hint: phone ? '还没有检查过连接。先在手机上打开织域，再检查一次。' : '还没有检查过连接。'};
    if (!fresh(peer)) return {label: '未确认', tone: 'none', hint: '上次检查的结果已经过期，再检查一次才知道现在的状态。'};
    if (peer.result?.unavailable === 'local_native_disabled')
        return {label: '受限', tone: 'warn', hint: '本机还没有启用手机接入，所以连不上这台手机。在「设置」的「织域成员」里启用。'};
    if (!phone && peer.result?.ssh_connected)
        return {label: '受限', tone: 'warn', hint: '能登录 SSH，但没有读到织域的信息。请确认织域正在那台设备上运行。'};
    if (peer.probe_state === 'suspect')
        return {label: '疑似离线', tone: 'warn', hint: '最近的连接检查失败，可以重试。'};
    return {label: '离线', tone: 'none', offline: true, hint: phone ? '请确认手机能上网，手机上的织域没有被系统关闭，再检查一次连接。'
        : '请确认它已开机并能上网，织域正在运行，再检查一次连接。'};
}

function deviceState(id) {
    if (id === LOCAL) {
        if (snapshot.busy) return {label: '连接中', tone: 'busy', hint: snapshot.message || '正在更新本机的接入。'};
        return snapshot.local.running ? {label: '在线', tone: 'good', hint: ''}
            : {label: '受限', tone: 'warn', hint: snapshot.message || '本机没有启用接入，其他设备连不上本机。在「设置」页签的「连接」里启用。'};
    }
    const peer = findPeer(id);
    return peer ? peerState(peer) : {label: '受限', tone: 'warn', hint: '等待授权。本机正在同步成员名册，完成后会自动连接。'};
}

const lastSeen = peer => [peer?.last_seen, peer?.confirmed_at].filter(Boolean).sort((a, b) => Date.parse(b) - Date.parse(a))[0];
const resourceSample = id => id === LOCAL ? snapshot.local_resources : findPeer(id)?.result?.resources || findPeer(id)?.last_resources;

// Windows 上报的是命令原文，中文系统里还会有乱码，所以只取版本号。
function systemName(id) {
    const raw = resourceSample(id)?.os || '', peer = findPeer(id);
    const build = Number(/10\.0\.(\d{5})/.exec(raw)?.[1]);
    if (build === 20348) return 'Windows Server 2022';
    if (build) return 'Windows ' + (build >= 22000 ? '11' : '10');
    if (raw && !raw.includes('\uFFFD')) return raw;
    const node = id === LOCAL ? snapshot.local : peer?.result?.node || peer?.last_node || sharedDevice(id);
    return platform(node?.platform) || '系统未知';
}

function nativeFacts(trace) {
    if (!trace || !Number.isFinite(trace.total_us)) return [];
    const phases = {validate:'校验',queue:'排队',prepare:'准备',broker:'常驻端点',spawn:'独立拨号',member_relay:'中转验证',
        native_header:'通道头',tls:'认证',http:'建流',ready:'等待就绪',rpc:'请求',check:'复核',cleanup:'清理'};
    const summary = [channelNames[trace.lane], (trace.total_us / 1000).toFixed(1) + ' ms',
        trace.rpc_reused ? '复用 RPC' : trace.quic_reused ? '复用 QUIC' : '',
        trace.member_relay ? '经成员设备中转' : route(trace.route),
        trace.failed_at ? (phases[trace.failed_at] || '请求') + '失败' : '成功'].filter(Boolean);
    const steps = Object.entries(phases).filter(([key]) => Number.isFinite(trace.stages_us?.[key]))
        .map(([key, label]) => label + ' ' + (trace.stages_us[key] / 1000).toFixed(1));
    return [['最近的手机请求', summary.join('，')], ['分段耗时 (ms)', steps.join('，')]];
}

function managementFacts(trace) {
    const ssh = trace?.ssh;
    if (!ssh || !Number.isFinite(trace.total_us)) return [];
    const ms = value => (value / 1000).toFixed(1) + ' ms';
    const method = ssh.fallback ? '兼容通道' : ssh.reused ? '复用 SSH' : '新建 SSH';
    return [['最近的管理请求', [method, route(trace.route), ms(trace.total_us)].filter(Boolean).join('，')],
        ['管理分段耗时', '排队 ' + ms(ssh.queue_us) + '，准备 ' + ms(ssh.setup_us) + '，收发 ' + ms(ssh.exchange_us)]];
}

// 诊断信息：设备 ID、代次、耗时和原始报错只出现在这里。
function deviceFacts(id) {
    const local = id === LOCAL, peer = findPeer(id), source = local ? snapshot.local : sharedDevice(id);
    const member = local ? snapshot.mesh?.members?.find(row => row.local) : source;
    const node = local ? snapshot.local : peer?.result?.node || peer?.last_node || {}, sample = resourceSample(id);
    const stamp = value => WeviarUI.stamp(value), phone = !local && isPhone(peer, source);
    return [
        ['连接方式', local ? '本机' : phone ? ['手机接入', route(peer?.last_native_attempt?.member_relay ? 'member_relay' : peer?.last_native_attempt?.route)].filter(Boolean).join('，')
            : route(peer?.result?.route) || '还没有确认'],
        ['运行账户', local ? snapshot.local.ssh_account : peer?.ssh_user],
        ['织域版本', node.version || node.device?.version],
        ['系统架构', sample?.arch],
        ['SSH 端口', phone ? '' : local ? snapshot.local.ssh_port : node.ssh_port],
        ['上次检查', stamp(peer?.last_checked)],
        ['最后连通', stamp(peer?.last_seen)],
        ['最近的业务响应', confirmed(peer) && confirmed(peer) + '，' + stamp(peer.confirmed_at)],
        ['检查结果', peer?.error || peer?.result?.message],
        ...managementFacts(peer?.channels?.management?.timing),
        ...nativeFacts(peer?.last_native_attempt),
        ['本机授权', !local && source?.incarnation && (source.applied === true ? '已就绪' : '等待应用')],
        ['设备 ID', local ? selfId() || '启用接入后显示' : id, true],
        ['成员代次', member?.incarnation, true],
        ['织域 ID', local && snapshot.mesh?.domain, true]
    ].filter(([, value]) => value != null && value !== '' && value !== false);
}

/* 设备列表和全部设备 */
function renderDeviceList() {
    const pending = new Set(snapshot.mesh?.migration_pending || []);
    const rows = deviceRows().map(({id, name, local, ...device}) => {
        const state = deviceState(id);
        return {id, name, label: state.label, tone: state.tone, note: local ? '本机' : pending.has(id) ? '等待迁入织域'
            : isPhone(findPeer(id), device) ? 'Android 手机' : systemName(id)};
    });
    updateList('devices', rows, () => {
        const all = link('#/devices', 'item', create('i'), create('b', '全部设备'));
        all.dataset.key = 'all';
        return [all, create('p', rows.length + ' 台设备', 'group'), ...rows.map(row => {
            const item = link('#/devices/' + row.id, 'item device-button', WeviarUI.thread(colorKey(row.id)),
                el('span', 'cut', create('b', row.name, 'device-label'), create('br'), create('span', row.note, 'meta')), WeviarUI.state(row.label, row.tone));
            item.dataset.key = item.dataset.endpoint = row.id;
            item.title = row.name;
            return item;
        })];
    });
    for (const item of $('devices').children) {
        if (item.dataset?.key) setCurrent(item, item.dataset.key === (layout.all ? 'all' : layout.selected));
    }
}

const staleResource = sample => !Number.isFinite(sample?.sampled_at) || Math.abs(Date.now() / 1000 - sample.sampled_at) > 60;
const percentOf = value => WeviarUI.percent(value);

function resourceRows() {
    return deviceRows().map(({id, name, local}) => {
        const peer = findPeer(id), state = deviceState(id), sample = resourceSample(id);
        const current = local || Boolean(fresh(peer) && peer.result?.node && peer.result.resources);
        const seen = lastSeen(peer);
        return {id, name, state, sample, stale: !current || staleResource(sample),
            note: state.tone === 'good' ? '等待资源数据' : state.tone === 'busy' ? '正在检查连接' : seen ? '最后在线 ' + time(seen) : '还没有连上过'};
    });
}

// 只看能放文件的磁盘。启动分区、软件包和容器的挂载点不参与「快满了」的判断，也不列在位置树里。
const systemMount = /^\/(boot|snap|run|dev|proc|sys|var\/(snap|lib\/(docker|containers?|lxd|lxc|kubelet|snapd)))(\/|$)/;
const systemFiles = new Set(['squashfs', 'tmpfs', 'devtmpfs', 'overlay', 'iso9660', 'erofs']);
function mainDisks(sample) {
    const all = sample?.disks || [], main = all.filter(disk => !systemMount.test(disk.path) && !systemFiles.has(disk.filesystem));
    return main.length ? main : all;
}
const fullestDisk = sample => mainDisks(sample).filter(disk => disk.total > 0 && Number.isFinite(disk.available))
    .sort((a, b) => a.available / a.total - b.available / b.total)[0];
const nearlyFull = disk => disk.total > 0 && disk.available / disk.total <= .1;

// 设备行一直保留，只改有变化的格子，滚动和焦点不受采样影响。
const overviewRows = new Map();
function drawOverviewDevices(rows) {
    updateList('overview-devices', rows.map(row => row.id), () => {
        overviewRows.clear();
        return [makeTable(['设备', '状态', 'CPU', '可用内存', '可用显存', '最满的磁盘'], rows.map(row => {
            const cells = Array.from({length: 6}, () => rowCell(''));
            const element = el('tr', '', ...cells);
            overviewRows.set(row.id, {element, cells, stamps: []});
            return element;
        }), 'data-table overview-table')];
    });
    for (const row of rows) {
        const view = overviewRows.get(row.id), sample = row.sample;
        const update = (index, value, build) => {
            const stamp = JSON.stringify([value]);
            if (view.stamps[index] === stamp) return;
            view.cells[index].replaceChildren(build());
            view.stamps[index] = stamp;
        };
        update(0, row.name, () => link('#/devices/' + row.id, 'link', deviceTag(row.id)));
        update(1, [row.state.label, row.state.tone], () => WeviarUI.state(row.state.label, row.state.tone));
        view.element.className = row.stale ? 'stale-row' : '';
        view.cells[2].colSpan = row.stale ? 4 : 1;
        for (const index of [3, 4, 5]) view.cells[index].hidden = row.stale;
        if (row.stale) {
            update(2, ['stale', row.note], () => txt(row.note));
            continue;
        }
        update(2, percentOf(sample.cpu?.percent), () => txt(percentOf(sample.cpu?.percent)));
        update(3, resourceBytes(sample.memory?.available), () => txt(resourceBytes(sample.memory?.available)));
        const gpus = sample.gpu_sampled_at && staleResource({sampled_at: sample.gpu_sampled_at})
            ? '等待显存数据' : (sample.gpus || []).map(gpu => resourceBytes(gpu.memory?.available)).join('，');
        update(4, gpus, () => txt(gpus));
        const disk = fullestDisk(sample), text = disk ? disk.path + ' 剩 ' + resourceBytes(disk.available) : '';
        update(5, [text, disk && nearlyFull(disk)], () => txt(text, disk && nearlyFull(disk) ? 'near' : ''));
    }
}

function renderAllDevices() {
    drawOverviewDevices(resourceRows());
    // 离线设备在表里已经写明，这里只提示需要处理的成员迁入失败。
    const errors = Object.entries(snapshot.mesh?.migration_errors || {}).map(([id, reason]) => [deviceName(id), String(reason)]);
    $('overview-warning').hidden = !errors.length;
    updateList('overview-issues', errors, () => errors.map(([name, reason]) => el('p', '', create('b', name + ' 没能迁入织域。'), reason)));
    $('refresh').disabled = Boolean(operation);
    setText('mesh-settings', snapshot.mesh?.domain ? '接纳设备' : '加入织域');
}

/* 单台设备 */
function metric(label, value, note, used, total) {
    return el('div', '', create('p', label, 'sub'), create('b', value),
        Number.isFinite(used) && total > 0 ? WeviarUI.meter(used, total, label) : null, create('p', note || '', 'meta'));
}

function memoryNote(memory) {
    const total = '共 ' + resourceBytes(memory?.total);
    const {free, reclaimable, available} = memory || {};
    return Number.isFinite(free) && reclaimable > 0 && free + reclaimable === available
        ? total + '，可用部分里有 ' + resourceBytes(reclaimable) + ' 要从缓存回收' : total;
}

const sampleTime = (stamp, stale) => !Number.isFinite(stamp) || stamp <= 0 ? '还没有资源数据' : stale ? WeviarUI.updated(stamp) : '';

function renderResources() {
    const id = layout.selected, isLocal = id === LOCAL, peer = findPeer(id), sample = resourceSample(id);
    const stale = staleResource(sample) || (!isLocal && !(peer?.result?.resources && fresh(peer)));
    show('device-sample-time', sampleTime(sample?.sampled_at * 1000, stale));
    const source = storageSource(id), canBrowse = isLocal || Boolean(source?.connection);
    $('device-open-storage').disabled = !canBrowse;
    const gpuTime = sample?.gpu_sampled_at ? WeviarUI.updated(sample.gpu_sampled_at * 1000) : '';
    updateList('resource-detail', [id, sample?.cpu, sample?.memory, sample?.gpus, sample?.gpu_status, gpuTime], () => {
        if (!sample) return ['CPU 占用', '可用内存', '可用显存'].map(label => metric(label, '…', '等待资源数据'));
        const {cpu, memory, gpus = []} = sample;
        return [
            metric('CPU 占用', percentOf(cpu?.percent), [cpu?.logical && cpu.logical + ' 核', cpu?.model].filter(Boolean).join('，'), cpu?.percent, 100),
            metric('可用内存', resourceBytes(memory?.available), memoryNote(memory), memory?.used, memory?.total),
            ...gpus.map(gpu => metric('可用显存', resourceBytes(gpu.memory?.available),
                [gpu.name, Number.isFinite(gpu.percent) && '占用 ' + percentOf(gpu.percent),
                    sample.gpu_status === 'partial' && '仅列出已识别的显卡', gpuTime].filter(Boolean).join('，'),
                gpu.memory?.used, gpu.memory?.total)),
            gpus.length ? null : metric('显卡', sample.gpu_status === 'complete' ? '没有独立显卡' : '未取得显卡信息', gpuTime)
        ];
    });
    updateList('device-disks', [id, source?.connection, canBrowse, sample?.disks, WeviarUI.assistantReady()], () => {
        if (!sample?.disks?.length) return [create('p', sample ? '没有取得磁盘信息。' : '还没有磁盘数据。', 'sub')];
        return sample.disks.flatMap(disk => {
            const near = nearlyFull(disk);
            const open = button(disk.path, () => openDeviceStorage(id, source?.object_storage ? undefined : disk.path, source?.connection), 'link mono');
            open.disabled = !canBrowse;
            const row = el('div', 'row', el('span', 'grow cut', open, disk.name && disk.name !== disk.path ? create('span', disk.name, 'meta disk-name') : null),
                el('span', 'wide disk-meter', WeviarUI.meter(disk.used, disk.total, disk.path + ' 占用')),
                create('span', '剩 ' + resourceBytes(disk.available) + '，共 ' + resourceBytes(disk.total), 'sub disk-left' + (near ? ' near' : '')));
            const help = near && WeviarUI.hand(deviceName(id) + ' 的 ' + disk.path + ' 快满了，看看能清理什么，删除前先问我');
            return help ? [row, el('div', 'line disk-help', help)] : [row];
        });
    });
}

function phoneMetrics({battery, screen, network}) {
    const cells = [];
    if (battery && battery.supported !== false && battery.present !== false) {
        const known = Number.isFinite(battery.percent) && battery.percent >= 0 && battery.percent <= 100;
        const charge = battery.charging === true ? (battery.percent === 100 ? '已充满' : '充电中') : battery.charging === false ? '未在充电' : '';
        const cell = metric('电量', known ? percentOf(battery.percent) : charge || '未知', known ? charge : '', known ? battery.percent : NaN, 100);
        // 电量是越少越要注意，和占用相反。
        if (known) cell.children[2].toggleAttribute('data-near', battery.percent <= 20 && !battery.charging);
        cells.push(cell);
    }
    if (network && network.supported !== false) {
        const names = {wifi:'Wi-Fi',cellular:'移动数据',ethernet:'有线网络',vpn:'VPN',bluetooth:'蓝牙',usb:'USB'};
        const links = Array.isArray(network.transports) ? network.transports.filter(name => Object.hasOwn(names, name)).map(name => names[name]) : [];
        const offline = network.available === false;
        const status = network.blocked ? '访问受限' : network.suspended ? '网络已暂停' : network.validated === false ? '可能上不了网' : '';
        const metered = network.metered === true ? '按流量计费' : network.metered === false ? '不按流量计费' : '';
        cells.push(metric('网络', offline ? '没有连接' : links.join(' 和 ') || (network.available ? '已连接' : '未知'), offline ? '' : [status, metered].filter(Boolean).join('，')));
    }
    if (screen && screen.supported !== false) {
        const display = ({1:'熄屏',2:'亮屏',3:'息屏显示',4:'息屏显示'})[screen.display_state] || (screen.interactive === true ? '亮屏' : '');
        const lock = screen.locked === true ? '已锁定' : screen.keyguard_showing === true ? '锁屏界面' : screen.locked === false ? '已解锁' : '';
        cells.push(metric('屏幕', lock || display || '未知', lock ? display : ''));
    }
    return cells.length ? cells : [create('p', '还没有收到手机的状态。', 'sub')];
}

function renderPhone(id, peer, source) {
    const node = peer?.result?.node || peer?.last_node || {}, sample = resourceSample(id);
    const current = Boolean(peer?.result?.node && fresh(peer));
    const old = stamp => !current || !(Math.abs(Date.now() - stamp) < 120000);
    show('phone-status-time', node.sampled_at_ms > 0 ? sampleTime(node.sampled_at_ms, old(node.sampled_at_ms)) : '');
    updateList('phone-status', [id, node.battery, node.screen, node.network], () => phoneMetrics(node));
    const disk = sample?.disks?.find(row => row.scope === 'internal_data' || row.path === '/data'), memory = sample?.memory;
    show('phone-resource-time', sampleTime(sample?.sampled_at * 1000, old(sample?.sampled_at * 1000)));
    updateList('phone-capacity', [id, disk, memory], () => [['可用存储', disk], ['可用内存', memory]]
        .filter(([, info]) => Number.isFinite(info?.available))
        .map(([label, info]) => metric(label, resourceBytes(info.available), info.total > 0 ? '共 ' + resourceBytes(info.total) : '', info.used, info.total)));
    const storage = storageSource(id)?.object_storage && storageSource(id);
    $('phone-storage').disabled = !storage?.connection;
    setText('phone-storage-note', storage?.connection ? '要开放更多文件夹，在手机织域的「存储」页添加。' : '现在看不到手机的文件。请确认手机已联网，本机已启用手机接入。');
    $('phone-control').hidden = !node.capabilities?.includes('android.screen.inspect');
    $('phone-control').disabled = Boolean(operation) || !peer?.connection || peer.result?.unavailable === 'local_native_disabled';
    $('phone-message').hidden = !source?.member || !source.incarnation || !node.capabilities?.includes('content.receive');
}

function renderDevice() {
    const id = layout.selected, isLocal = id === LOCAL, peer = isLocal ? null : findPeer(id);
    const source = isLocal ? snapshot.local : sharedDevice(id), node = isLocal ? snapshot.local : peer?.result?.node || peer?.last_node;
    const phone = !isLocal && isPhone(peer, source), state = deviceState(id), online = state.tone === 'good';
    const name = deviceName(id), caps = node?.capabilities || source?.capabilities || [], sample = resourceSample(id);
    if (renderedDevice !== id) {
        renderedDevice = id;
        $('connection-details').open = false;
        $('device-scroll').scrollTop = 0;
    }
    if (phone && layout.tab !== 'overview') {
        layout.tab = 'overview';
        syncAddress(true);
    }
    setText('device-title', name);
    $('device-thread').style.setProperty('--c', WeviarUI.color(colorKey(id)));
    $('device-status').dataset.tone = state.tone;
    setText('device-status', state.label);
    const model = phone && node?.device ? [node.device.manufacturer, node.device.model].filter(Boolean).join(' ') : '';
    const system = phone ? (node?.device?.os_version ? 'Android ' + node.device.os_version : 'Android') : systemName(id);
    setText('device-platform', [model, system, online && !isLocal && !phone && route(peer?.result?.route)].filter(Boolean).join('，'));

    const canCheck = Boolean(peer) && !online, canOpen = Boolean(peer) && !phone && !state.offline;
    $('device-check').hidden = !canCheck;
    $('device-recheck').hidden = !peer || canCheck;
    $('device-check').disabled = $('device-recheck').disabled = Boolean(operation) || Boolean(peer?.checking);
    $('device-terminal').hidden = !canOpen;
    $('device-terminal').disabled = Boolean(operation);
    $('device-terminal').className = online ? 'btn primary' : 'btn';
    $('device-session').hidden = phone || !(isLocal || online) || !caps.some(cap => cap.startsWith('agent.'));
    $('device-session').className = isLocal ? 'btn primary' : 'btn';
    if (!phone) $('phone-control').hidden = $('phone-message').hidden = true;
    $('retire-member').hidden = isLocal || !source?.incarnation;
    $('retire-member').disabled = Boolean(operation);

    // 离线，或者从来没有连上过：先说明现状和办法，不摆旧数字。
    const away = !online && state.tone !== 'warn' && (state.offline || !sample), seen = lastSeen(peer);
    show('device-message-text', away ? '' : state.hint);
    $('device-message').hidden = away || !state.hint;
    $('device-message').dataset.tone = state.tone === 'warn' ? 'warn' : 'none';
    $('device-away').hidden = !away;
    updateList('device-away', [away, id, name, state, seen, WeviarUI.assistantReady()], () => !away ? [] : [
        create('b', state.tone === 'busy' ? '正在检查连接' : state.offline ? '现在连不上这台设备' : '还没有确认这台设备的状态'),
        create('p', [seen && WeviarUI.glue('最后在线是', time(seen)) + '。', state.hint, state.offline && '之前的会话和文件登记都还在。'].filter(Boolean).join('')),
        state.tone === 'busy' ? null : WeviarUI.hand(name + ' 上线后告诉我')]);

    const tabs = phone ? [] : deviceTabs;
    $('device-tabs').hidden = !tabs.length;
    updateList('device-tabs', [id, tabs.length], () => tabs.map(([key, label]) => {
        const tab = link('#/devices/' + id + (key === 'overview' ? '' : '/' + key), '', label);
        tab.dataset.key = key;
        return tab;
    }));
    for (const tab of $('device-tabs').children) setCurrent(tab, tab.dataset.key === layout.tab);
    const managing = ['care', 'settings'].includes(layout.tab);
    $('device-overview').hidden = layout.tab !== 'overview';
    $('device-terminals').hidden = layout.tab !== 'terminal';
    $('device-manage').hidden = !managing;
    if (managing) renderManage(id);
    else leaveManagement();
    if (layout.tab === 'terminal') renderTerminals(id);
    if (layout.tab !== 'overview') return;
    $('computer-main').hidden = phone || away;
    $('phone-main').hidden = !phone || away;
    if (phone) renderPhone(id, peer, source);
    else if (!away) renderResources();
    const facts = deviceFacts(id);
    updateList('device-facts', facts, () => facts.flatMap(([label, value, mono]) => [create('dt', label), create('dd', String(value), mono ? 'mono' : '')]));
}

const management = () => typeof nodeManagement === 'undefined' ? null : nodeManagement;
const leaveManagement = () => management()?.leave();

// 维护和设置共用同一个管理面板。本机多出几项只对自己有效的设置。
function renderManage(id) {
    const panel = management();
    if (!panel) return;
    const parts = panel.parts(layout.tab), wanted = parts.some(([key]) => key === layout.part) ? layout.part : parts[0][0];
    const reason = panel.view(id, layout.tab, wanted), part = panel.page() || wanted;
    if (part !== wanted && !reason) {
        // 上一项写入还没结束，留在原来的分类。
        layout.part = part;
        syncAddress(true);
    }
    $('management-panel').hidden = Boolean(reason);
    $('manage-away').hidden = !reason;
    updateList('manage-away', [id,reason], () => reason ? [create('b', reason[0]), create('p', reason[1]),
        findPeer(id)?.connection ? link('#/devices/' + id + '/settings/config', 'btn', '连接设置') : null] : []);
    const local = id === LOCAL && !reason;
    $('local-node').hidden = !local || part !== 'node';
    $('local-agents').hidden = !local || part !== 'agents';
    $('local-link').hidden = !local || part !== 'config';
    if (local) renderLocal(part);
}

function renderLocal(part) {
    const {local, autostart, launcher_update: launcher} = snapshot, busy = Boolean(operation);
    if (part === 'node') {
        const updating = ['checking', 'downloading', 'switching'].includes(snapshot.update?.phase);
        $('autostart-row').hidden = !autostart;
        if (autostart) {
            const enabled = autostart.enabled === true;
            $('autostart-toggle').setAttribute('aria-checked', String(enabled));
            $('autostart-toggle').disabled = busy || updating || launcher?.phase === 'pending' || !!autostart.error || (!enabled && !!autostart.message);
            setText('autostart-state', operation === 'set-autostart' ? '正在保存…' : autostart.error ? '状态未知' : enabled ? '已开启' : '已关闭');
            show('autostart-message', autostart.error || autostart.message);
        }
        const notes = {unregistered: '还没有登记。从旧版迁移过来的设备在这里补充登记，以后更新时会一起更新启动器。', registered: '已登记，更新织域时会一起更新。',
            pending: '织域已切换到新版，正在替换启动器…', complete: '已更新到当前版本。', error: '织域已切换到新版，启动器没有更新成功。'};
        $('launcher-row').hidden = !launcher;
        if (launcher) {
            setText('launcher-status', [launcher.message || notes[launcher.phase] || '', launcher.path].filter(Boolean).join(' '));
            setText('launcher-register', launcher.phase === 'unregistered' ? '登记启动器' : '更改位置');
            $('launcher-register').disabled = busy || updating || launcher.phase === 'pending';
            $('launcher-refresh').hidden = launcher.phase !== 'error';
            $('launcher-refresh').disabled = busy || updating;
        }
        $('local-service').hidden = snapshot.can_exit !== true;
        $('exit-node').disabled = busy;
        $('local-node').hidden = !autostart && !launcher && snapshot.can_exit !== true;
    } else if (part === 'agents') {
        $('mcp-address').value = location.origin + '/mcp';
        const available = canOpenClaude(null, true);
        setText('settings-claude-console-note', available ? '在新标签页里打开本机 Claude Code 的独立协作台。' : '本机的 Claude Code 还不能用。请先安装并登录，再重新检测。');
        updateList('settings-claude-action', [available, local.name, busy], () => {
            const open = claudeLink(null, true);
            open.disabled = !available || busy;
            return [open];
        });
    } else if (part === 'config') {
        const enabled = Boolean(local.ssh_enabled ?? local.running);
        if (portValue !== local.ssh_port && document.activeElement !== $('local-port')) {
            portValue = local.ssh_port;
            $('local-port').value = portValue || 22;
        }
        setText('local-connection-status', snapshot.message || (enabled ? '其他设备可以用 SSH 登录本机。' : '已暂停，其他设备不能用 SSH 登录本机。'));
        $('enable').hidden = enabled;
        $('disable').hidden = !enabled;
        $('enable').disabled = snapshot.busy || enabled || busy;
        $('disable').disabled = snapshot.busy || !enabled || busy;
        $('local-port').disabled = snapshot.busy || enabled;
    }
}

function openDeviceStorage(id, path, connection, nativePath = false) {
    const source = id === LOCAL ? 'local' : 'peer/' + id;
    // 先写好要去的地址，免得历史里多留一条上次看的文件夹。
    trails[STORAGE] = path && !nativePath ? [id, path] : [id];
    activate(STORAGE);
    storageView.openLocation(source, path, connection, nativePath);
}

let androidControlPanel = null;
function openAndroidControl(peer, source) {
    if (!androidControlPanel) androidControlPanel = WeviarAndroidControl.create({
        call: (id, args) => api({action:'android-control',id,arguments:args})
    });
    androidControlPanel.open({device:peer.endpoint,connection:peer.connection,
        member:source?.member,incarnation:source?.incarnation,name:source?.name || peerName(peer)});
}

/* 终端 */
function renderTerminals(endpoint) {
    const local = endpoint === LOCAL, peer = findPeer(endpoint), tab = {kind: 'sessions', endpoint}, key = keyFor(tab);
    const device = local ? snapshot.local : peer?.result?.node;
    const supported = Boolean(device?.capabilities?.includes('terminal.sessions'));
    const current = sessionPanels.get(key), opened = terminalResults.get(keyFor({kind: 'terminal', endpoint}));
    const items = supported ? current?.items || [] : [], busy = Boolean(operation);
    const phase = !supported ? 'unavailable' : current?.listLoading ? 'loading' : current?.listError ? 'error' : Array.isArray(current?.items) ? 'ready' : 'idle';
    $('terminal-new').hidden = $('terminal-refresh').hidden = !supported;
    $('terminal-new').disabled = $('terminal-refresh').disabled = busy;
    const failure = phase === 'error' ? '没能读取终端列表：' + current.listError + (items.length ? '。下面是上次的结果。' : '') : '';
    const notice = failure || current?.message || (opened?.phase === 'manual' ? opened.message : opened?.phase === 'failed' ? '没有打开终端：' + opened.message : '');
    show('work-message', notice);
    $('work-message').dataset.tone = failure || (!current?.message && opened?.phase === 'failed') ? 'error' : 'none';
    const command = (supported && current?.command) || opened?.command || '';
    $('work-command-panel').hidden = !command;
    if ($('work-command').value !== command) $('work-command').value = command;
    async function end(id) {
        const connection = findPeer(endpoint)?.connection;
        if (await WeviarUI.confirm({title: '结束终端', description: '结束 ' + deviceName(endpoint) + ' 上的终端 ' + id.slice(0, 8) + '？',
            impact: '里面正在运行的程序会退出。', confirmLabel: '结束终端'}) && sessionPanels.get(key) === current) {
            changeTerminalSession(tab, 'close', id, undefined, connection);
        }
    }
    updateList('work-sessions', [key, items, phase, busy, Boolean(peer)], () => {
        if (!items.length) {
            const empty = {
                unavailable: peer || local ? ['这台设备没有提供持久终端', local ? '更新本机的织域后再看。' : '仍然可以打开普通的 SSH 终端。要用持久终端，请先连上并更新那台设备。'] : ['还没有连上这台设备', '检查连接后再查看终端。'],
                ready: ['还没有持久终端', '新建一个，关掉窗口后里面的程序也会继续运行。']
            }[phase];
            return empty ? [el('div', 'empty', create('b', empty[0]), create('p', empty[1]))] : phase === 'error' ? [] : [create('p', '正在读取终端…', 'sub')];
        }
        return [makeTable(['终端', '窗口', '进程号', ''], items.map(session => {
            const attach = btn('接回', () => changeTerminalSession(tab, 'attach', session.id)), close = btn('结束', () => end(session.id), 'plain');
            attach.disabled = close.disabled = busy;
            const name = create('span', session.id.slice(0, 8), 'mono');
            name.title = session.id;
            const row = el('tr', 'session-row', rowCell(el('span', 'line', name, session.wsl_distribution ? txt('WSL ' + session.wsl_distribution, 'sub') : null)),
                rowCell(txt(session.attached ? '已在别处打开' : '没有打开', 'sub')), rowCell(session.pid == null ? '' : String(session.pid)),
                rowCell(el('div', 'line row-actions', attach, close)));
            row.dataset.session = session.id;
            return row;
        }))];
    });
    if (supported && !current && !busy && !choosingTerminal) queueMicrotask(() => {
        if (layout.active === DEVICE && !layout.all && layout.tab === 'terminal' && layout.selected === endpoint
            && !operation && !choosingTerminal && !sessionPanels.has(key)) changeTerminalSession(tab, 'list');
    });
}

// 项目页在指定目录里新建终端时使用。
function openTab(kind, peer) {
    selectDevice(peer.endpoint, 'terminal');
    return keyFor({kind, endpoint: peer.endpoint});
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
    state.message = {list: '', new: '正在新建终端…', attach: '正在打开终端…', close: '正在结束终端…'}[action];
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
                    state.message = '设备的连接已经变化，请重新选择要接回的终端。';
                    render();
                    return;
                }
                changeTerminalSession(tab, 'attach', result.session.id, undefined, connection);
            });
        }
        if (action === 'close') state.items = state.items.filter(session => session.id !== id);
        if (action === 'attach') {
            state.command = result.launched ? '' : result.ssh_command || '';
            state.message = result.launched ? '已在系统终端里打开。是否接上以终端窗口为准。' : '';
        }
    }, message => {
        if (sessionPanels.get(key) !== state) return;
        state.message = message;
        if (action === 'list') {
            state.message = '';
            state.listLoading = false;
            state.listError = message || '读取失败';
        }
    });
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
            const option = new Option('WSL ' + name, name);
            option.disabled = !available;
            select.append(option);
        }
        const note = $('terminal-shell-note');
        note.hidden = available && !failure;
        note.textContent = failure || '更新那台设备的织域后，才能新建 WSL 的持久终端。';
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
    const key = keyFor({kind: 'terminal', endpoint: peer.endpoint}), name = peerName(peer), pending = {phase: 'opening'};
    terminalResults.set(key, pending);
    return perform({action: 'terminal', endpoint: peer.endpoint, connection: peer.connection,
        wsl_distribution: distribution || undefined}, result => {
        if (terminalResults.get(key) !== pending) return;
        terminalResults.set(key, {phase: result.launched ? 'launched' : 'manual', message: result.message || '没有自动打开终端窗口。', command: result.launched ? '' : result.ssh_command});
        if (result.launched) show('operation-message', '已在系统终端里打开 ' + name + '，登录结果以终端窗口为准');
        else selectDevice(peer.endpoint, 'terminal');
    }, message => {
        if (terminalResults.get(key) !== pending) return;
        terminalResults.set(key, {phase: 'failed', message});
        show('operation-message', '没有打开 ' + name + ' 的终端：' + message, 'danger');
    });
}

/* Claude Code 协作台 */
function canOpenClaude(peer, local = false) {
    const target = local ? snapshot.local : peer?.result?.node;
    return Boolean(target?.capabilities?.includes('agent.claude-code.console'));
}

function claudeLink(peer, local = false, currentProject) {
    const target = local ? {endpoint:LOCAL,name:snapshot.local.name || '本机'} : peer;
    const open = btn('打开协作台', () => {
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
    });
    open.disabled = Boolean(operation);
    return open;
}

/* 设置 */
function renderSettings() {
    const list = settingPages.filter(([key]) => key !== 'ai' || snapshot.ai_runtime);
    if (!list.some(([key]) => key === layout.setting)) {
        layout.setting = 'members';
        syncAddress(true);
    }
    updateList('settings-nav', list, () => [...list.map(([key, label]) => {
        const item = link('#/settings/' + key, 'item', create('i'), create('b', label));
        item.dataset.key = key;
        return item;
    }), create('p', '某台设备自己的设置，在那台设备的页面里。', 'group')]);
    for (const item of $('settings-nav').children) if (item.dataset?.key) setCurrent(item, item.dataset.key === layout.setting);
    for (const [key] of settingPages) $('setting-' + key).hidden = key !== layout.setting;
    if (layout.setting === 'members') renderMembers();
    // 只在进入时读取一次，之后的普通刷新不动没保存的表单。
    if (layout.setting === 'ai' && shownSetting !== 'ai') weviarAiSettings.open();
    shownSetting = layout.setting;
}

async function retireMember(member, conflict = false) {
    if (!member?.incarnation || operation) return;
    const name = (member.name || member.endpoint) + (conflict ? '（入域 ' + member.incarnation + '，签名身份 ' + member.member + '）' : '');
    const domain = snapshot.mesh?.domain;
    if (!await WeviarUI.confirm({title: '移出织域', description: '把 ' + name + ' 移出织域？',
        impact: '它不能再访问其他成员设备，其他设备也不再连接它。离线的设备会在恢复连接后同步。', confirmLabel: '移出织域'}) || snapshot.mesh?.domain !== domain) return;
    return perform({action: 'mesh-retire', endpoint: member.endpoint, incarnation: member.incarnation, member: member.member}, () => {
        if (layout.selected === member.endpoint) {
            layout.selected = LOCAL;
            layout.all = true;
            saveLayout();
            syncAddress(true);
        }
        show('operation-message', '已移出织域，离线的设备会在恢复连接后同步');
    });
}

function memberProjectSync(state) {
    const labels = {pending: '项目等待同步', in_flight: '正在同步项目', applied: '', not_confirmed: '项目同步还没有确认', error: '项目同步失败'};
    if (!state || typeof labels[state.phase] !== 'string') return '';
    let text = state.phase === 'applied' && state.dirty ? labels.pending : labels[state.phase];
    if (state.phase === 'error' || state.phase === 'not_confirmed') {
        if (state.error) text += '：' + state.error;
        if (Number.isSafeInteger(state.retry_seconds) && state.retry_seconds > 0) text += '，' + state.retry_seconds + ' 秒后重试';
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
    if (!await WeviarUI.confirm({title: '启用手机接入', description: '让本机可以和织域里的 Android 手机直接通信？',
        impact: '本机的成员资料会升级为 v2，身份不变。请先把参与同步的电脑和 Windows SSH 授权助手更新到支持手机接入的版本。',
        confirmLabel: '启用手机接入', soft: true})) return;
    const current = localNativeMember();
    if (!canEnableNative() || snapshot.mesh.domain !== domain
        || ['endpoint', 'member', 'incarnation'].some(key => current?.[key] !== member[key])) return;
    return perform({action:'mesh-native-enable'}, () => {
        const enabled = snapshot.mesh?.domain === domain && localNativeMember()?.native === true;
        show('operation-message', enabled ? '已启用手机接入，可以接纳手机了' : '已提交启用手机接入，请核对本页显示的状态', enabled ? 'good' : 'warn');
    });
}

function renderMembers() {
    const mesh = snapshot.mesh || {};
    const joined = Boolean(mesh.domain), broken = Boolean(mesh.conflicted || mesh.unavailable);
    const locked = !snapshot.mesh || broken || Boolean(operation);
    show('mesh-domain', mesh.unavailable ? '读不到本机的成员名册，访问已暂停。' : mesh.conflicted ? '本机的入域身份有冲突，访问已暂停。请在其他成员设备上处理。'
        : joined ? '' : mesh.left ? '本机已退出织域。' : '本机还没有加入织域。加入后，成员设备之间可以互相访问。');
    show('mesh-error', mesh.error || '');
    $('mesh-admin-row').hidden = !mesh.requires_shared_admin;
    $('mesh-enroll').hidden = joined || broken;
    $('mesh-accept-form').hidden = $('mesh-leave').hidden = $('mesh-leave-row').hidden = !joined || broken;
    for (const id of ['mesh-create', 'mesh-request', 'mesh-leave', 'mesh-admin']) $(id).disabled = locked;
    $('mesh-accept').disabled = locked || !previewApplication();
    const native = localNativeMember(mesh)?.native;
    $('mesh-native-panel').hidden = !joined || broken;
    $('mesh-native-status').textContent = native === true ? '本机已启用。' : native === false ? '本机尚未启用，还不能和手机互相访问。' : '还没有读到本机的状态，请更新织域后再看。';
    $('mesh-native-enable').hidden = native === true;
    $('mesh-native-enable').disabled = !canEnableNative(mesh);
    if (joined) {
        $('mesh-request-result').hidden = true;
        $('mesh-code').value = '';
    }
    const localId = snapshot.directory_self || snapshot.local?.endpoint || '';
    $('local-device-id').textContent = localId || '启用接入后显示';
    $('copy-local-id').disabled = !localId;
    const named = id => devices.get(id)?.name || id;
    const pending = mesh.migration_pending || [];
    show('mesh-pending', pending.length ? '等待迁入织域：' + pending.map(id => {
        const reason = mesh.migration_errors?.[id];
        return reason ? named(id) + '（' + reason + '）' : named(id);
    }).join('、') : '');
    const unsynced = mesh.pending_sync || [];
    show('mesh-propagation', unsynced.length ? (mesh.left ? '退出通知还没有送到：' : '成员变更还没有同步到：') + unsynced.map(named).join('、') : '');

    const rows = (mesh.members || []).map(member => {
        const local = member.local === true, peer = findPeer(member.endpoint);
        const state = local ? {label: '本机', tone: 'good'} : peer ? peerState(peer) : {label: '受限', tone: 'warn'};
        return {member, local, label: state.label, tone: state.tone, name: devices.get(member.endpoint)?.name || member.name || member.endpoint,
            phone: !local && isPhone(peer, member), sync: local ? '' : mesh.sync_errors?.[member.endpoint] || (isPhone(peer, member) ? '' : memberProjectSync(mesh.project_sync?.[member.endpoint]))};
    });
    const conflicts = new Map((mesh.conflicts || []).map(member => [member.member + '/' + member.incarnation,
        {member, conflict: true, local: member.local === true, label: '身份冲突', tone: 'warn', name: member.name || member.endpoint}]));
    updateList('members', [rows, [...conflicts.values()], locked], () => {
        if (!rows.length && !conflicts.size) return [create('p', '还没有成员。', 'sub')];
        return [...rows, ...conflicts.values()].map(({member, local, label, tone, name, phone, sync, conflict}) => {
            const notes = conflict ? ['访问已暂停。请移出不再使用的那一个。', '入域 ' + member.incarnation, '签名身份 ' + member.member]
                : [phone ? 'Android 手机' : member.ssh_user && '运行账户 ' + member.ssh_user, !local && member.applied !== true && '等待本机授权', sync];
            const title = WeviarUI.dev(local ? colorKey(LOCAL) : member.endpoint, name);
            const row = el('div', 'row member-row', el('div', 'grow', conflict ? title : link('#/devices/' + (local ? LOCAL : member.endpoint), 'link', title),
                ...notes.filter(Boolean).map(note => create('p', note, conflict ? 'diagnostic' : ''))), WeviarUI.state(label, tone));
            if (conflict && !local) {
                const retire = btn('移出织域', () => retireMember(member, true));
                retire.disabled = locked || !joined;
                row.append(retire);
            }
            row.dataset.endpoint = member.endpoint;
            return row;
        });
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
        } catch { /* 完整签名由后端核验。 */ }
    }
    $('mesh-preview').textContent = profile ? '将接纳 ' + (profile.name || '新设备') + '，设备 ID ' + profile.endpoint
        : code ? '认不出这段申请码，请从新设备重新复制。' : '';
    return profile;
}

/* 云盘用量和限额。数据在这里读取和合并，文件页显示容量，限额在对话框里改。 */
let cloudData = null, cloudRequest = null, cloudFetched = 0, cloudEditing = null;
let cloudCapacityLoading = false, cloudCapacityRefresh = false, cloudError = '';
const cloudCapacities = new Map();
const cloudPartStamps = new WeakMap();
function updateCloudPart(root, values, build) {
    const stamp = JSON.stringify(values);
    if (cloudPartStamps.get(root) === stamp) return;
    root.replaceChildren(...build());
    cloudPartStamps.set(root, stamp);
}
function cloudUsage(cloud, direction, period) {
    const usage = cloud.usage[direction], day = period === 'day';
    return {used: day ? usage.today : usage.bytes, limit: cloud.policy[direction + (day ? '_day_limit' : '_limit')], remaining: day ? usage.day_remaining : usage.remaining};
}
function quotaPressure(cloud) {
    return ['upload', 'download'].some(direction => ['day', 'month'].some(period => {
        const {used, limit} = cloudUsage(cloud, direction, period);
        return limit != null && (limit === 0 || used / limit >= .9);
    }));
}
const cloudLabel = cloud => cloud.label || cloud.name;
const formatLimit = (value, rate = false) => value == null ? '不限' : resourceBytes(value) + (rate ? '/s' : '');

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
    drawCloudDialog();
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
    cloudRequest = (async () => {
        try {
            const startedAt = performance.now();
            const data = await api({action: 'storage-cloud-summary', refresh: force});
            if (!Array.isArray(data.remotes)) throw new Error('读到的云盘用量格式不对。');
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
            cloudError = '';
            publishCloud();
            refreshCloudCapacities(force);
        } catch (error) {
            cloudError = error.message;
        } finally {
            cloudFetched = Date.now();
            cloudRequest = null;
        }
    })();
    return cloudRequest;
}

function cloudCapacityText(cloud) {
    const {free, free_estimated, used, total} = cloud.quota || {};
    return [Number.isFinite(free) ? (free_estimated ? '约剩 ' : '剩 ') + resourceBytes(free) : '服务商没有提供剩余容量',
        Number.isFinite(total) ? '共 ' + resourceBytes(total) : '', Number.isFinite(used) ? '已用 ' + resourceBytes(used) : ''].filter(Boolean).join('，')
        + (cloud.capacity_stale && cloud.capacity_sampled_at ? '。' + WeviarUI.updated(cloud.capacity_sampled_at * 1000) : '');
}

// 近 7 天的流量和当前用量。刷新时只改数字，不收起明细，也不动滚动位置。
function cloudDetail() {
    return el('div', 'cloud-detail', el('div', 'cloud-limits'), create('p', '', 'meta cloud-note'),
        el('section', 'cloud-trend', el('div', 'line', create('h3', '近 7 天流量', 'grow'), el('span', 'meta chart-legend', el('i', 'traffic-key upload'), '上传', el('i', 'traffic-key download'), '下载')),
            el('div', 'traffic-chart'), el('details', 'sub history-disclosure', create('summary', '每天的用量'), el('div', 'history-scroll')),
            create('p', '还没有流量记录。', 'sub history-empty')));
}

function cloudLimitContent(cloud) {
    const cell = (direction, period) => {
        const {used, limit, remaining} = cloudUsage(cloud, direction, period);
        const near = limit != null && (limit === 0 || used / limit >= .9);
        return rowCell(txt(limit == null ? resourceBytes(used) : '剩 ' + resourceBytes(remaining) + '，已用 ' + resourceBytes(used), near ? 'near' : ''));
    };
    return [makeTable(['', '今天', '本月', '现在的速度'], ['upload', 'download'].map(direction => el('tr', '',
        rowCell(direction === 'upload' ? '上传' : '下载'), cell(direction, 'day'), cell(direction, 'month'), rowCell(speedText(cloud.usage[direction].speed)))))];
}

function updateCloudDetails(root, cloud) {
    updateCloudPart(root.querySelector('.cloud-limits'), [cloud.policy, cloud.usage], () => cloudLimitContent(cloud));
    const notes = [cloud.usage.upload.uncertain || cloud.usage.download.uncertain ? '有传输没有完整记录，用量是估计值。' : '',
        cloud.legacy_unallocated ? '旧记录缺少日期，没有计入今天的用量。' : ''].filter(Boolean);
    updateCloudPart(root.querySelector('.cloud-note'), notes, () => notes);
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
        return el('div', 'traffic-day', bars, create('span', String(day.date).slice(5).replace('-', '/')));
    }));
    const disclosure = root.querySelector('.history-disclosure');
    disclosure.hidden = !history.length;
    root.querySelector('.history-empty').hidden = Boolean(history.length);
    const scroller = root.querySelector('.history-scroll'), top = scroller.scrollTop;
    updateCloudPart(scroller, history, () => [makeTable(['日期', '上传', '下载'],
        [...history].reverse().map(day => el('tr', '', rowCell(day.date), rowCell(resourceBytes(day.upload)), rowCell(resourceBytes(day.download)))))]);
    scroller.scrollTop = top;
}

function drawCloudDialog() {
    const cloud = cloudEditing && $('cloud-policy-dialog').open && cloudData?.remotes.find(row => row.name === cloudEditing.remote);
    if (!cloud) return;
    setText('cloud-policy-note', cloudCapacityText(cloud) + (cloud.capacity_warning ? '。' + cloud.capacity_warning : ''));
    updateCloudDetails($('cloud-details'), cloud);
}

function editCloudPolicy(name) {
    const cloud = cloudData?.remotes.find(row => row.name === name);
    if (!cloud) return;
    if (cloud.stale) { WeviarUI.toast('这个云盘所在的设备现在连不上，恢复连接后再改', 'warn'); return; }
    cloudEditing = {remote: name, connection: cloud.connection, saving: false};
    setText('cloud-policy-title', cloudLabel(cloud) + ' 的容量和限额');
    const fields = el('div', 'policy-matrix', create('span'), create('b', '上传'), create('b', '下载'));
    for (const [suffix, label, factor] of [['_day_limit', '每天最多 (GiB)', 2 ** 30], ['_limit', '每月最多 (GiB)', 2 ** 30], ['_rate', '最快速度 (MiB/s)', 2 ** 20]]) {
        fields.append(create('span', label));
        for (const direction of ['upload', 'download']) {
            const key = direction + suffix, input = create('input');
            input.type = 'number';
            input.name = key;
            input.min = '0';
            input.step = 'any';
            input.placeholder = '不限';
            input.setAttribute('aria-label', (direction === 'upload' ? '上传' : '下载') + label);
            input.value = cloud.policy[key] == null ? '' : String(cloud.policy[key] / factor);
            fields.append(input);
        }
    }
    $('cloud-policy-fields').replaceChildren(fields);
    $('cloud-details').replaceChildren(cloudDetail());
    $('cloud-reset-zone').value = cloud.policy.zone;
    $('cloud-reset-time').value = cloud.policy.reset;
    $('cloud-policy-error').textContent = '';
    $('cloud-policy-form').querySelector('[type=submit]').disabled = false;
    $('cloud-policy-dialog').showModal();
    drawCloudDialog();
    fields.querySelector('input').focus({preventScroll: true});
}

async function saveCloudPolicy(event) {
    event.preventDefault();
    const editing = cloudEditing;
    if (!editing || editing.saving) return;
    const form = $('cloud-policy-form'), policy = {zone: $('cloud-reset-zone').value, reset: $('cloud-reset-time').value};
    for (const input of form.querySelectorAll('input[type=number]')) {
        const rate = input.name.endsWith('_rate');
        const value = input.value === '' ? null : Math.round(input.valueAsNumber * (rate ? 2 ** 20 : 2 ** 30));
        if (value !== null && (!Number.isSafeInteger(value) || value < (rate ? 1 : 0))) {
            $('cloud-policy-error').textContent = rate ? '速度要大于 0，留空表示不限。' : '额度要填 0 或更大的数，留空表示不限。';
            input.focus();
            return;
        }
        policy[input.name] = value;
    }
    const submit = form.querySelector('[type=submit]');
    submit.disabled = true;
    editing.saving = true;
    try {
        await api({action: 'storage-cloud-policy', remote: editing.remote, connection: editing.connection, policy});
        if (cloudEditing === editing) $('cloud-policy-dialog').close();
        show('operation-message', '已保存限额，之后新开始的复制按它执行');
        cloudFetched = 0;
        await refreshCloud(true);
    } catch (error) {
        if (cloudEditing === editing && $('cloud-policy-dialog').open) $('cloud-policy-error').textContent = error.message;
        else WeviarUI.toast(editing.remote + ' 的限额没有保存：' + error.message, 'danger');
    } finally {
        editing.saving = false;
        if (cloudEditing === editing) submit.disabled = false;
    }
}

/* 会话页和项目页共用的目标、只读缓存和项目会话 */
let messagePage;
// 只缓存这个面板的读取结果。连接变化时清空，正在进行的读取也一起作废。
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

let agentPage;
const agentsView = () => agentPage ||= createAgentPage(api);
function openProjectChat(target, provider, binding, session) {
    agentsView();
    move({active: AGENTS, selected: target.id});
    agentPage.openProject(target, provider, binding, session);
}
function messagesPage() {
    return messagePage ||= createMessages(api, folder => openDeviceStorage(LOCAL, folder, null, true));
}

/* 后台传输。推送中断时按需轮询。 */
// 一次复制的两端。别的设备执行的任务以它自己的视角写位置，这里换成本机看到的设备。
function transferEnds(job) {
    const owner = job.owner_device || LOCAL;
    const device = location => {
        const source = String(location?.source || ''), id = source.startsWith('peer/') ? source.slice(5) : owner;
        return id === selfId() ? LOCAL : id;
    };
    return [device(job.source), device(job.destination)];
}
function transferState(job) {
    if (job.phase === 'unknown') return ['待核实', 'warn'];
    if (job.phase !== 'running') return job.failure?.code === 'conflict' ? ['有同名文件', 'warn']
        : ({queued: ['排队中', 'none'], complete: ['已完成', 'none'], cancelled: ['已停止', 'none'], error: [job.lifecycle === 'not_started' ? '没有开始' : '失败', 'error']})[job.phase] || [job.phase || '未知', 'none'];
    return job.lifecycle === 'preparing' ? ['准备中', 'busy'] : job.lifecycle === 'unknown' ? ['待核对', 'warn'] : job.lifecycle === 'recovering' ? ['正在核对', 'busy'] : ['传输中', 'busy'];
}
const transferRatio = job => job.phase === 'complete' ? 1 : job.total > 0 ? Math.max(0, Math.min(1, (job.bytes || 0) / job.total)) : 0;
function transferText(job) {
    if (job.phase === 'unknown') return job.lifecycle_error || '打开文件明细可再次核对远端回执。';
    const helped = job.mode === 'segmented' && job.assisted_bytes > 0 ? '其他设备协助接收 ' + resourceBytes(job.assisted_bytes) : '';
    if (job.phase !== 'running') return job.failure?.message || job.error || (job.phase !== 'complete' ? '' : [job.total > 0 && '共 ' + resourceBytes(job.total), helped].filter(Boolean).join('，'));
    if (job.lifecycle === 'preparing') return (job.preparing ? '正在' + job.preparing + '，' : '') + '还没有开始传输';
    if (job.lifecycle === 'unknown') return job.lifecycle_error || '暂时不确定写入有没有结束，会自动再查。';
    if (job.lifecycle === 'recovering') return '正在核对写入有没有结束。';
    const all = job.total > 0 ? resourceBytes(job.total) : '';
    if (job.stage === 'verify') return '已收完 ' + all + '，正在校验';
    if (job.stage === 'segments' && all && job.bytes >= job.total) return ['已收完 ' + all, '正在确认最后的分片', helped].filter(Boolean).join('，');
    const parts = [all ? resourceBytes(job.bytes || 0) + '，共 ' + all : '', Number.isFinite(job.speed) ? WeviarUI.rate(job.speed) : '', helped];
    const text = parts.filter(Boolean).join('，') || '正在传输';
    return job.stage === 'materialize' ? '正在写入目标设备，' + text : text;
}
// 已结束的加上开始时间，方便认出是哪一次。
function transferNote(job) {
    const started = !['running', 'queued'].includes(job.phase) && job.created && WeviarUI.when(job.created * 1000);
    return [transferText(job), started && (started === '刚刚' ? started : started + ' ') + '开始'].filter(Boolean).join('，');
}
let fallbackJobs = null;
const transferJobs = () => (panelLive ? snapshot?.storage_status?.jobs : fallbackJobs || snapshot?.storage_status?.jobs) || [];
function drawActivity() {
    const running = transferJobs().filter(job => job.phase === 'running' || job.phase === 'queued').length + (storageView.queued?.() || 0)
        + (['downloading', 'switching'].includes(snapshot?.update?.phase) ? 1 : 0);
    $('activity-count').hidden = !running;
    setText('activity-count', String(running || ''));
    $('open-activity').title = running ? '后台活动，' + running + ' 项进行中' : '后台活动';
}

/* 绘制 */
// 本机提供这个页面，所以总算在线，没有启用接入时也一样。
const onlineDevices = () => deviceRows().filter(row => row.local || deviceState(row.id).tone === 'good');
function renderConnection() {
    const tone = connectionError ? 'error' : snapshot ? 'good' : 'none';
    $('current-device').dataset.tone = $('host-name').dataset.tone = tone;
    setText('host-name', snapshot?.local.name || (connectionError ? '本机未连接' : '正在连接…'));
    const online = !snapshot ? 0 : onlineDevices().length;
    setText('summary', connectionError ? '连接中断，正在重试' : !snapshot ? '正在读取本机'
        : snapshot.mesh?.domain ? '本机，共 ' + online + ' 台设备在线' : '本机，还没有加入织域');
    show('api-error', connectionError);
}

function renderNav() {
    for (const item of $('main-nav').querySelectorAll?.('[data-key]') || []) setCurrent(item, item.dataset.key === layout.active);
    $('bar').toggleAttribute('data-home', layout.active === HOME);
    const name = pages.find(([key]) => key === layout.active)[1];
    document.title = (layout.active === DEVICE && !layout.all && snapshot ? deviceName(layout.selected) : name) + ' - 织域';
}

const homePage = () => typeof weviarHome === 'undefined' ? null : weviarHome;

function render() {
    if (exitStatus) {
        $('node-workspace').hidden = true;
        $('exit-view').hidden = false;
        $('main-nav').dataset.exited = 'true';
        $('current-device').dataset.tone = $('host-name').dataset.tone = exitStatus === 'stopped' ? 'error' : 'none';
        setText('host-name', exitStatus === 'stopped' ? '本机已停止' : '本机正在停止');
        setText('summary', '');
        show('exit-status', exitStatus === 'stopped' ? '本机的织域已停止。重新打开 Weviar 就能恢复。' : '正在停止本机的织域…');
        return;
    }
    renderNav();
    renderConnection();
    if (!snapshot) return;
    $('console-loading').hidden = true;
    if (!layout.selected || (layout.selected !== LOCAL && !sharedDevice(layout.selected))) {
        const missing = layout.active === DEVICE && !layout.all && layout.selected;
        layout.selected = LOCAL;
        if (missing) {
            layout.all = true;
            syncAddress(true);
        }
    }
    const active = layout.active;
    for (const [key, , , view] of pages) $(view).hidden = key !== active;
    $('home-view').hidden = active !== HOME || Boolean(layout.run);
    $('run-view').hidden = active !== HOME || !layout.run;
    // 工作区只属于会话页，中控侧栏在中控页里没有意义。
    if ((WeviarUI.side.key === 'work' && active !== AGENTS) || (WeviarUI.side.key === 'ai' && active === HOME)) WeviarUI.side.close();
    if (active !== AGENTS) agentPage?.suspend();
    if (active !== DEVICE) leaveManagement();
    if (active !== SETTINGS) shownSetting = '';
    drawActivity();
    storageView.drawActivity?.();
    // 先按地址定好页面里的位置，再显示。反过来的话，页面会按上一次的位置把地址改回去。
    if (arrival === active) {
        arrival = '';
        const page = {[AGENTS]: agentsView, [STORAGE]: () => storageView, [PROJECTS]: () => projectView, [MESSAGES]: messagesPage}[active]();
        page.visit?.(trails[active]);
    }
    if (typeof createMessages === 'function' && (active === MESSAGES || messagePage)) messagesPage().visible(active === MESSAGES);
    if (active === HOME) homePage()?.show(layout.run);
    else if (active === DEVICE) {
        renderDeviceList();
        $('devices-all').hidden = !layout.all;
        $('device-one').hidden = layout.all;
        if (layout.all) {
            leaveManagement();
            renderAllDevices();
        } else renderDevice();
    } else if (active === AGENTS) agentsView().show();
    else if (active === STORAGE) { storageView.show(); refreshCloud(); }
    else if (active === PROJECTS) projectView.show();
    else if (active === SETTINGS) renderSettings();
}

/* 请求、推送和快照 */
async function api(payload, {signal} = {}) {
    const response = await fetch('/api/nodes', payload ? {
        method: 'POST',
        headers: {'Content-Type': 'application/json', 'X-Workbench-Node': snapshot.csrf,
            ...(payload.id==='agent.claude.attach'||payload.arguments?.inline_images||payload.action==='weviar-ai'&&payload.inline_images?.length?{'X-Weviar-Attachments':'1'}:{})},
        body: JSON.stringify(payload), signal
    } : {cache: 'no-store', headers: snapshot?.csrf ? {'X-Workbench-Node': snapshot.csrf} : {}});
    const value = await response.json().catch(() => null);
    if (!response.ok) {
        const error = new Error(value?.error || '本机的织域没有完成这次请求。');
        error.status = response.status;
        throw error;
    }
    if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('本机的织域返回了无效的响应。');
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
                fallbackJobs = null;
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
    if (!value.local || !Array.isArray(value.peers)) throw new Error('本机状态的格式无效。');
    if (installedVersion && value.local.version !== installedVersion) {
        location.reload();
        return;
    }
    installedVersion = value.local.version;
    if (snapshot && changes.mesh && value.mesh?.domain !== snapshot.mesh?.domain) {
        $('mesh-application').value = $('mesh-code').value = '';
        $('mesh-request-result').hidden = true;
    }
    const devicesChanged = changes.mesh || changes.peers || changes.storage_devices || changes.directory || changes.local || !snapshot;
    if (devicesChanged) {
        clearChangedConnections(snapshot, value);
        devices = indexDevices(value);
        storageView.sync(value);
    }
    const firstSnapshot = !snapshot;
    snapshot = value;
    if (devicesChanged) WeviarUI.registerDevices([selfId() || LOCAL, ...devices.keys()]);
    if (firstSnapshot) homePage()?.start(api, Boolean(value.ai_runtime));
    updateInProgress = ['checking', 'downloading', 'switching'].includes(value.update?.phase);
    nextRead = Date.now() + (value.busy || updateInProgress || value.peers.some(peer => peer.checking) ? 1500 : 8000);
    connectionError = '';
    renderConnection();
    if (changes.management_jobs) document.dispatchEvent(new Event('wevia-management-jobs'));
    if (changes.mesh || changes.local || changes.peers || changes.directory || changes.storage_devices || changes.update || changes.busy !== undefined ||
            changes.claude_discovery || changes.agent_skills || changes.custom_name !== undefined || changes.message !== undefined ||
            changes.autostart !== undefined || changes.launcher_update) {
        render();
    } else {
        if (changes.storage_status) drawActivity();
        if (layout.active === HOME && (changes.storage_status || changes.local_resources)) homePage()?.refresh();
        if (changes.local_resources && layout.active === DEVICE) {
            if (layout.all) renderAllDevices();
            else if (layout.tab === 'overview' && !$('computer-main').hidden) renderResources();
        }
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
        connectionError = updateInProgress ? '正在切换到新版本，马上会重新连接。'
            : '连不上本机的织域。请确认它正在运行，页面会自动重试。';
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

/* 操作 */
const checkDevice = () => findPeer(layout.selected) && perform({action: 'check', endpoint: layout.selected},
    () => show('operation-message', '已开始检查 ' + deviceName(layout.selected) + ' 的连接'));
const factText = rows => rows.map(([label, value]) => label + '：' + value).join('\n');
$('refresh').addEventListener('click', () => perform({action: 'recheck'}, () => show('operation-message', '已开始检查全部设备的连接')));
$('device-check').addEventListener('click', checkDevice);
$('device-recheck').addEventListener('click', checkDevice);
$('device-copy').addEventListener('click', () => {
    const facts = new Map(deviceFacts(layout.selected).map(row => [row[0], row[1]]));
    copyValue(factText([['名称', deviceName(layout.selected)], ['系统', systemName(layout.selected)], ['织域版本', facts.get('织域版本') || '未知'], ['设备 ID', facts.get('设备 ID')]]));
});
$('device-copy-facts').addEventListener('click', () => copyValue(factText([['名称', deviceName(layout.selected)], ...deviceFacts(layout.selected)])));
$('retire-member').addEventListener('click', () => retireMember(devices.get(layout.selected)));
$('device-open-storage').addEventListener('click', () => openDeviceStorage(layout.selected, undefined, storageSource(layout.selected)?.connection));
$('device-session').addEventListener('click', () => {
    const id = layout.selected;
    activate(AGENTS);
    agentPage.compose(id);
});
$('device-terminal').addEventListener('click', () => {
    const peer = findPeer(layout.selected);
    if (peer) openTerminal(peer);
});
$('terminal-new').addEventListener('click', () => newTerminalSession({kind: 'sessions', endpoint: layout.selected}));
$('terminal-refresh').addEventListener('click', () => changeTerminalSession({kind: 'sessions', endpoint: layout.selected}, 'list'));
$('copy-command').addEventListener('click', () => copyValue($('work-command').value, $('work-command')));
$('phone-control').addEventListener('click', () => {
    const peer = findPeer(layout.selected);
    if (!operation && peer?.connection && !$('phone-control').hidden && !$('phone-control').disabled)
        openAndroidControl(peer, sharedDevice(layout.selected));
});
$('phone-storage').addEventListener('click', () => {
    const storage = storageSource(layout.selected);
    if (storage?.object_storage && storage.connection) openDeviceStorage(layout.selected, undefined, storage.connection);
});
$('phone-message').addEventListener('click', () => {
    const member = sharedDevice(layout.selected);
    if ($('phone-message').hidden || !member?.member || !member.incarnation) return;
    messagesPage().select({endpoint:layout.selected,member:member.member,incarnation:member.incarnation});
    activate(MESSAGES);
});
$('mesh-create').addEventListener('click', () => perform({action:'mesh-create'}));
$('mesh-native-enable').addEventListener('click', enableNativeMember);
$('mesh-request').addEventListener('click', () => perform({action:'mesh-join-request'}, reply => {
    if (snapshot.mesh?.domain) return;
    $('mesh-code').value = reply.code;
    const minutes = Math.ceil(reply.expires_in / 60);
    $('mesh-code-label').textContent = '把这段申请码粘贴到任一成员设备的本页' + (Number.isFinite(minutes) ? '，' + minutes + ' 分钟内有效' : '');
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
        show('operation-message', '已接纳设备');
    });
});
$('mesh-leave').addEventListener('click', async () => {
    const domain = snapshot.mesh?.domain;
    if (await WeviarUI.confirm({title: '退出织域', description: '让本机退出织域？',
        impact: '其他设备不能再访问本机，本机也不能再访问它们。要回来得重新申请加入。', confirmLabel: '退出织域'}) && domain && snapshot.mesh?.domain === domain) {
        return perform({action:'mesh-leave'});
    }
});
$('mesh-admin').addEventListener('click', async () => {
    if (await WeviarUI.confirm({title: '安装 SSH 授权助手', description: '允许织域按成员名册维护 Windows 管理员账户的登录公钥？',
        impact: 'Windows 会请求一次管理员批准。', confirmLabel: '安装授权助手', soft: true}))
        perform({action:'mesh-enable-shared-admin'});
});
$('copy-local-id').addEventListener('click', () => copyValue(selfId()));
$('copy-mcp').addEventListener('click', () => copyValue($('mcp-address').value, $('mcp-address')));
$('launcher-register').addEventListener('click', async () => {
    const path = await WeviarUI.ask({title: '登记启动器', label: '平时双击打开的 Wevia.exe 或 wevia 的完整路径',
        value: snapshot.launcher_update?.path || '', confirmLabel: '登记启动器'});
    if (path) perform({action:'launcher-register', path});
});
$('launcher-refresh').addEventListener('click', () => perform({action:'launcher-refresh'}));
$('autostart-toggle').addEventListener('click', () => {
    const enabled = !snapshot.autostart.enabled;
    perform({action:'set-autostart',enabled}, () => {
        show('operation-message', enabled ? '下次登录 Windows 时会自动启动织域' : '已关闭自动启动，本机的织域继续运行');
    });
});
$('exit-node').addEventListener('click', async () => {
    if (await WeviarUI.confirm({title: '停止织域服务', description: '停止本机的织域？', soft: true,
        impact: '其他设备会连不上本机，这个页面也会断开。持久终端里的程序继续运行。', confirmLabel: '停止服务'})) return perform({action: 'exit-node'});
});
$('local-link').addEventListener('submit', event => {
    event.preventDefault();
    perform({action: 'enable', ssh_port: Number($('local-port').value)}, () => show('operation-message', '正在启用本机的 SSH 接入'));
});
$('disable').addEventListener('click', async () => {
    if (await WeviarUI.confirm({title: '暂停 SSH 接入', description: '暂停本机的 SSH 接入？', soft: true,
        impact: '其他设备暂时不能用 SSH 登录本机，正在使用的连接会断开。', confirmLabel: '暂停接入'}))
        return perform({action: 'disable'}, () => show('operation-message', '正在暂停本机的 SSH 接入'));
});
$('cloud-policy-form').addEventListener('submit', saveCloudPolicy);
$('cloud-policy-cancel').addEventListener('click', () => $('cloud-policy-dialog').close());
$('open-activity').addEventListener('click', () => WeviarUI.side.key === 'activity' ? WeviarUI.side.close() : storageView.openActivity?.());

/* 地址和刷新 */
document.addEventListener('click', event => {
    const target = event.target.closest?.('a[href^="#/"]');
    if (!target || event.defaultPrevented || event.button || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    visit(target.getAttribute('href'));
});
if (typeof window !== 'undefined') window.addEventListener?.('hashchange', () => {
    if (location.hash === address()) return;
    readAddress(location.hash);
    saveLayout();
    syncAddress(true);
    render();
});

async function update() {
    if (document.hidden || exitStatus === 'stopped') return;
    if (!exitStatus && snapshot) {
        if (layout.active === STORAGE) { storageView.show(); refreshCloud(); }
        if (layout.active === PROJECTS) projectView.show();
    }
    if (!panelLive && Date.now() >= nextRead) await load();
    startPanelEvents();
    if (snapshot && !panelLive && !exitStatus && (layout.active === HOME || WeviarUI.side.key === 'activity')) {
        const jobs = await storageView.refreshTransferSummary();
        if (panelLive) return;
        fallbackJobs = jobs;
        drawActivity();
        if (layout.active === HOME) homePage()?.refresh();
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
    const commands = pages.map(([key, label]) => ({label, hint: '页面', run: () => activate(key)}));
    for (const [key, label] of settingPages) if (key !== 'ai' || snapshot.ai_runtime)
        commands.push({label, hint: '设置', run: () => move({active: SETTINGS, setting: key})});
    for (const {id, name, local, ...device} of deviceRows()) {
        const known = () => id === LOCAL || devices.has(id), peer = findPeer(id);
        const open = (label, run) => commands.push({label, hint: '设备', run: () => { if (known()) run(); }});
        open(name, () => selectDevice(id));
        if (!local && !peer) continue;
        open('浏览 ' + name + ' 的文件', () => openDeviceStorage(id, undefined, storageSource(id)?.connection));
        if (isPhone(peer, device)) continue;
        if (local || agentProviders(agentTarget(id)).length) open('在 ' + name + ' 新建会话', () => { activate(AGENTS); agentPage.compose(id); });
        if (peer) open('打开 ' + name + ' 的终端', () => openTerminal(findPeer(id)));
        open('查看 ' + name + ' 的进程', () => selectDevice(id, 'care', 'processes'));
    }
    return commands;
});
if (typeof location !== 'undefined') readAddress(location.hash);
setInterval(update, 2000);
render();
update();

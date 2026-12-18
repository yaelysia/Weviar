const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

function element() {
    return {
        children: [], dataset: {}, textContent: '', style: {}, classList: {toggle() {}, add() {}},
        append(...nodes) { this.children.push(...nodes); },
        replaceChildren(...nodes) { this.children = nodes; this.replacements = (this.replacements || 0) + 1; },
        setAttribute(name, value) { this[name] = value; },
        addEventListener(name, listener) { this['on' + name] = listener; }
    };
}

async function check() {
    const elements = new Map();
    function get(id) {
        if (!elements.has(id)) elements.set(id, element());
        return elements.get(id);
    }
    // nodes.html initially places the service controls in the updates panel.
    const service = get('local-service');
    const updates = get('setting-updates'), startup = get('setting-startup');
    const notice = element();
    service.parentNode = updates;
    updates.children = [service, notice];
    for (const panel of [updates, startup]) {
        panel.querySelector = selector => selector === '.notice' && panel === updates ? notice : null;
        panel.insertBefore = (child, before) => {
            const prior = child.parentNode;
            prior.children = prior.children.filter(node => node !== child);
            child.parentNode = panel;
            panel.children.splice(before ? panel.children.indexOf(before) : panel.children.length, 0, child);
        };
    }
    const endpoint = 'a'.repeat(64);
    let reply = {
        local: {name: '本机', platform: 'linux', mode: 'workbench'},
        peers: [{endpoint, ssh_user: 'old', name: '工作机'}],
        mesh: {domain: 'mesh-a', members:[{endpoint, name:'工作机',incarnation:'v1',applied:true,ssh_user:'old'}],migration_pending:[]},
        directory: [], workbench_endpoint: endpoint
    };
    let fetchNodes = async () => ({ok: true, json: async () => reply});
    const storageSnapshots = [];
    let eventStream = null;
    class EventStream {
        constructor(url) { this.url = url; this.handlers = {}; eventStream = this; }
        addEventListener(name, callback) { this.handlers[name] = callback; }
        send(name, data) { this.handlers[name]({data: JSON.stringify(data)}); }
        close() { this.closed = true; }
    }
    const statuses = [], toasts = [];
    const context = vm.createContext({
        storageView: {sync: value => storageSnapshots.push(value), show() {}, setCloudRows() {}, openLocation() {}, setStatusStream() {}, receiveStatus: data => statuses.push(data), refreshTransferSummary: async () => []},
        document: {hidden: true, getElementById: get, createElement: element, addEventListener() {}},
        location: {origin: 'http://localhost'}, setInterval() {}, endpoint, EventSource: EventStream,
        fetch: (...args) => fetchNodes(...args), TypeError, TextDecoder, atob: globalThis.atob, WeviarUI: {confirm: async () => true, setCommands() {}, toast: (...args) => toasts.push(args)}
    });
    vm.runInContext(fs.readFileSync('nodes.js', 'utf8'), context);
    const run = script => vm.runInContext(script, context);
    const code = 'wevia-join-v1.' + Buffer.from(JSON.stringify({profile: {name:'新设备',endpoint}})).toString('base64url');
    get('mesh-application').value = code;
    assert.equal(run('previewApplication().endpoint'), endpoint);
    get('mesh-application').value = 'not a code';
    assert.equal(run('previewApplication()'), undefined);
    await run('load()');
    run('selectDevice(endpoint)');
    assert.equal(get('device-title').textContent, '工作机');
    assert.equal(get('devices').children.flatMap(group => group.children.filter(row => row.className.startsWith('device-button'))).length, 2);
    const actions = () => get('capabilities').children.map(row => row.children[1]?.textContent);
    assert.ok(actions().includes('打开终端'));
    assert.ok(!actions().includes('打开同步协作台'), '退役的协作台不能作为旧设备的回退入口');
    assert.equal(run('canOpenClaude({endpoint,result:{node:{capabilities:[]}}})'), false);
    assert.equal(run('canOpenClaude({endpoint,result:{node:{capabilities:["agent.claude-code.console"]}}})'), true);

    // Open from the phone header. A protected image must leave the tree usable.
    const beforePhone = reply, beforeFetch = fetchNodes;
    vm.runInContext(fs.readFileSync('android-control.js', 'utf8'), context);
    get('android-control-dialog').showModal = function () { this.open = true; };
    get('android-control-dialog').close = function () { this.open = false; };
    get('android-image').removeAttribute = function (name) { delete this[name]; };
    reply = {...reply, peers:[{endpoint, connection:'phone', result:{node:{capabilities:['android.screen.inspect']}}}]};
    await run('load()');
    const phoneCalls = [];
    fetchNodes = async (_, options) => {
        const cmd = JSON.parse(options.body);
        phoneCalls.push([cmd.action,cmd.id,cmd.arguments.device,cmd.arguments.connection]);
        return {ok:true,json:async () => cmd.id === 'android.control.status' ? {platform:{available:true}}
            : {partial:true, image_error:'screenshot_secure_window',nodes:[{node_ref:'one',text:'合成元素'}]}};
    };
    assert.equal(get('computer-main').hidden, true);
    assert.equal(get('phone-control').hidden, false);
    assert.equal(get('device-terminal').hidden, true);
    get('phone-control').onclick();
    await new Promise(resolve => setImmediate(resolve));
    get('android-refresh').onclick();
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(phoneCalls, ['android.control.status','android.screen.inspect'].map(id => ['android-control', id, endpoint, 'phone']));
    assert.equal(get('android-image').hidden, true);
    assert.match(get('android-image-note').textContent, /系统禁止/);
    assert.equal(get('android-nodes').children[0].textContent, '合成元素');
    const nodeOptions = get('android-nodes').children;
    const nodeReplacements = get('android-nodes').replacements;
    get('android-nodes').value = 'one';
    get('android-nodes').onchange();
    assert.equal(get('android-nodes').children, nodeOptions, 'Selecting an element must reuse its current observation DOM');
    assert.equal(get('android-nodes').replacements, nodeReplacements, 'A control-state render must not rebuild the element list');
    get('android-dismiss').onclick();
    reply = beforePhone;
    fetchNodes = beforeFetch;

    const gossip = 'b'.repeat(64);
    reply = {...reply, directory: [{id:gossip, name:'仅发现', platform:'linux', capabilities:[]}]};
    await run('load()');
    assert.equal(run('devices.has("' + gossip + '")'), false);
    assert.equal(get('device-title').textContent, '工作机');
    assert.equal(get('device-terminal').hidden, false);
    assert.equal(get('phone-main').hidden, true);
    const mesh = reply.mesh;
    reply = {...reply, mesh:{...mesh,members:[]}, peers:[]};
    await run('load()');
    assert.equal(run('layout.selected'), 'local');
    reply = {...reply, mesh, peers:[{endpoint,ssh_user:'old',name:'工作机'}]};
    await run('load()');
    run('selectDevice(endpoint)');
    const sampled = {sampled_at: Date.now()/1000, cpu: {model: 'Fixture CPU', logical: 8, percent: 25}, memory: {used: 1024, total: 2048}, disks: [{path: '/data', used: 512, total: 1024, available: 512}], gpus: []};
    reply = {...reply, local_resources: sampled, peers: [{...reply.peers[0], last_resources: sampled}]};
    await run('load()');
    const flatten = node => typeof node === 'string' ? [node] : [node.textContent, ...node.children.flatMap(flatten)];
    assert.ok(flatten(get('resource-detail')).includes('Fixture CPU'));
    assert.ok(get('device-sample-time').textContent.includes('上次采样'));
    assert.ok(flatten(get('device-disks')).includes('/data'));
    assert.equal(get('overview-view').hidden, true);
    run('activate(OVERVIEW)');
    assert.equal(get('overview-devices').children[0].children[1].children.length, 2);
    assert.equal(get('device-view').hidden, true);
    const summaryValue = index => flatten(get('overview-metric-' + index).children[1]).at(-1);
    const peer = {...reply.peers[0], last_checked: new Date().toISOString(), result: {
        node: {version: '0.8.25'}, resources: {...sampled, sampled_at: sampled.sampled_at - 61}
    }};
    reply = {...reply, peers: [peer]};
    await run('load()');
    assert.equal(summaryValue(0), '2 / 2');
    assert.ok(flatten(get('overview-devices')).some(text => text?.includes('等待最新资源采样')));
    assert.equal(flatten(get('overview-transfers').children[1]).at(-1), '— / 2');
    assert.ok(get('summary').textContent.includes('2 台设备在线'));
    reply = {...reply, peers: [{...peer, result: {...peer.result, resources: sampled}}]};
    await run('load()');
    assert.equal(summaryValue(0), '2 / 2');
    assert.equal(summaryValue(1), '未知');
    assert.equal(summaryValue(2), '未知');
    const overviewTable = get('overview-devices').children[0];
    const overviewCells = overviewTable.children[1].children.flatMap(row => row.children);
    const replacements = overviewCells.map(cell => cell.replacements);
    reply = {...reply, local_resources: {...sampled, sampled_at: sampled.sampled_at + .5}};
    await run('load()');
    assert.equal(get('overview-devices').children[0], overviewTable);
    assert.deepEqual(overviewCells.map(cell => cell.replacements), replacements);
    reply = {...reply, local_resources: {...reply.local_resources, cpu: {...sampled.cpu, percent: 26}}};
    await run('load()');
    assert.equal(get('overview-devices').children[0], overviewTable);
    assert.deepEqual(overviewCells.map((cell, index) => cell.replacements - replacements[index]),
        overviewCells.map((_, index) => index === 1 ? 1 : 0));
    reply = {...reply, local_resources: {...sampled, memory: {available: 0}, gpus: [{name: 'Fixture GPU', memory: {available: 0}}]}};
    await run('load()');
    assert.equal(summaryValue(1), '0 B');
    assert.equal(summaryValue(2), '0 B');
    run('selectDevice(endpoint)');
    run("terminalResults.set('terminal:' + endpoint, {command: 'old'}); sessionPanels.set('sessions:' + endpoint, {items: []})");
    reply = {...reply, peers: [{endpoint, ssh_user: 'new'}]};
    await run('load()');
    assert.equal(run('terminalResults.size + sessionPanels.size'), 0);
    assert.equal(storageSnapshots.at(-1), reply);
    run("sessionPanels.set('sessions:' + endpoint, {items: ['previous membership']})");
    reply = {...reply, mesh:{...mesh, members:[{...mesh.members[0], incarnation:'rejoined'}]}};
    await run('load()');
    assert.equal(run('sessionPanels.size'), 0);
    reply = {...reply, mesh};
    await run('load()');

    run('document.hidden = false; activate(OVERVIEW); startPanelEvents()');
    assert.equal(eventStream.url, '/api/nodes-events');
    let fallbackReads = 0;
    context.storageView.refreshTransferSummary = async () => {
        fallbackReads++;
        return [{phase:'running',speed:2048}];
    };
    await run('update()');
    assert.equal(fallbackReads, 1);
    assert.ok(flatten(get('overview-transfers')).includes('2 KiB/s'));
    let finishFallback;
    context.storageView.refreshTransferSummary = () => new Promise(resolve => { finishFallback = resolve; });
    const pendingFallback = run('update()');
    eventStream.send('snapshot', {...reply, storage_status: {jobs: []}});
    finishFallback([{phase:'running',speed:4096}]);
    await pendingFallback;
    assert.ok(flatten(get('overview-transfers')).includes('0 / 2'));
    assert.equal(run('overviewFallbackJobs'), null);
    run('activate(OVERVIEW)');
    eventStream.send('patch', {storage_status: {jobs: [{phase:'running',speed:1024}]}});
    assert.ok(flatten(get('overview-transfers')).includes('1 / 2'));
    assert.ok(flatten(get('overview-transfers')).includes('1 KiB/s'));
    eventStream.send('patch', {message: '推送状态', storage_status: {jobs: [{id: 'sample'}]}});
    assert.equal(run('snapshot.message'), '推送状态');
    assert.equal(run('snapshot.peers[0].endpoint'), endpoint);
    assert.equal(statuses.at(-1).jobs[0].id, 'sample');
    run('document.hidden = true; stopPanelEvents()');
    assert.equal(eventStream.closed, true);

    const oldPanel = reply;
    reply = null;
    await assert.rejects(run('api()'), /无效的响应/);

    reply = oldPanel;
    run('activate(SETTINGS)');
    assert.equal(get('mesh-leave').hidden,false);
    assert.equal(get('mesh-enroll').hidden,true);
    assert.equal(get('exit-node').hidden, true);
    reply = {...reply, can_exit: true, csrf: 'token'};
    await run('load()');
    assert.equal(get('exit-node').hidden, false);
    const originalPanel = reply;
    reply = {...reply, autostart: {enabled: true}};
    await run('load()');
    assert.equal(service.parentNode, startup);
    assert.equal(get('autostart-toggle')['aria-checked'], 'true');
    reply = originalPanel;
    await run('load()');
    assert.deepEqual(updates.children, [service, notice]);
    assert.equal(startup.children.includes(service), false);
    const membershipWrites = [];
    fetchNodes = async (_url, options) => {
        if (!options.body) return {ok: true, json: async () => reply};
        const command = JSON.parse(options.body);
        membershipWrites.push(command);
        if (command.action === 'mesh-leave') reply = {...reply, mesh: {
            domain: null, left: true, members: [], migration_pending: [], pending_sync:[endpoint]
        }, peers: []};
        return {ok: true, json: async () => command.action === 'mesh-join-request'
            ? {code, expires_in:600} : {accepted:true}};
    };
    const settled = async () => { while (run('Boolean(operation)')) await new Promise(resolve => setImmediate(resolve)); };
    get('mesh-application').value = code;
    get('mesh-application').oninput();
    assert.equal(get('mesh-accept').disabled, false);
    get('mesh-accept-form').onsubmit({preventDefault() {}});
    await settled();
    assert.deepEqual(membershipWrites.pop(), {action:'mesh-accept',code});
    assert.equal(get('mesh-application').value, '');
    await run('retireMember(devices.get(endpoint))');
    assert.deepEqual(membershipWrites.pop(), {action:'mesh-retire',endpoint,incarnation:'v1'});
    const conflictOne = {endpoint:gossip, member:'c'.repeat(64), incarnation:'e'.repeat(32), name:'同名',ssh_user:'fixture'};
    const conflictTwo = {...conflictOne,member:'d'.repeat(64)};
    reply = {...reply, mesh:{...mesh,conflicts:[conflictOne, conflictTwo, conflictOne]}};
    await run('load()');
    assert.equal(run('devices.has("' + gossip + '")'), false);
    const conflicts=get('members').children[0].children.slice(-2);
    assert.equal(conflicts.length,2);
    assert.ok(flatten(conflicts[0]).includes('签名身份 ' + conflictOne.member));
    assert.ok(flatten(conflicts[1]).includes('签名身份 ' + conflictTwo.member));
    assert.equal(conflicts[1].children.at(-1).children.length,1);
    await conflicts[1].children.at(-1).children[0].onclick();
    await settled();
    assert.deepEqual(membershipWrites.pop(),{action:'mesh-retire',endpoint:gossip,member:conflictTwo.member,incarnation:conflictTwo.incarnation});
    reply = {...reply, mesh:{...mesh, domain:null, conflicted:true}};
    await run('load()');
    assert.equal(get('mesh-enroll').hidden,true);
    assert.match(get('mesh-domain').textContent,/身份冲突/);
    reply = originalPanel;
    await run('load()');
    await get('mesh-leave').onclick();
    await settled();
    assert.deepEqual(membershipWrites.pop(), {action:'mesh-leave'});
    assert.equal(get('node-workspace').hidden === true, false);
    assert.equal(get('mesh-enroll').hidden,false);
    assert.match(get('mesh-propagation').textContent,/退出通知/);
    await get('mesh-request').onclick();
    assert.equal(get('mesh-code').value,code);
    assert.match(get('mesh-code-label').textContent,/10 分钟/);
    assert.equal(get('mesh-request-result').hidden,false);
    reply = originalPanel;
    await run('load()');
    assert.equal(get('mesh-code').value,'');
    assert.equal(get('mesh-enroll').hidden,true);
    // Native admission is an explicit local action; displayed success comes from the refreshed roster.
    const beforeNative = reply, membershipFetch = fetchNodes, originalConfirm = context.WeviarUI.confirm;
    const localMember = {endpoint:'b'.repeat(64), member:'c'.repeat(64), incarnation:'native-enrollment',
        name:'本机',local:true,native:false};
    const nativePanel = native => ({...beforeNative, mesh:{...beforeNative.mesh,
        members:[{...localMember,native}, ...beforeNative.mesh.members]}});
    reply = nativePanel(false);
    await run('load()');
    for (const id of ['mesh-native-panel','mesh-native-status','mesh-native-enable'])
        assert.ok(fs.readFileSync('nodes.html','utf8').includes('id="' + id + '"'), id);
    assert.equal(get('mesh-native-panel').hidden,false);
    assert.equal(get('mesh-native-enable').disabled,false);
    assert.match(get('mesh-native-status').textContent,/尚未启用/);
    const nativeWrites = [];
    let failNative = false;
    fetchNodes = async (_url, options) => {
        if (!options.body) return {ok:true,json:async () => reply};
        nativeWrites.push(JSON.parse(options.body));
        if (failNative) return {ok:false,status:409,json:async () => ({error:'请先更新授权助手。'})};
        reply = nativePanel(true);
        return {ok:true,json:async () => ({accepted:true})};
    };
    context.WeviarUI.confirm = async () => false;
    await get('mesh-native-enable').onclick();
    assert.equal(nativeWrites.length,0);
    context.WeviarUI.confirm = async request => {
        assert.match(request.impact,/v2/);
        assert.match(request.impact,/授权助手/);
        return true;
    };
    await get('mesh-native-enable').onclick();
    assert.deepEqual(nativeWrites,[{action:'mesh-native-enable'}]);
    assert.equal(get('mesh-native-enable').hidden,true);
    assert.match(get('mesh-native-status').textContent,/已启用/);
    await get('mesh-native-enable').onclick();
    assert.equal(nativeWrites.length,1,'already enabled must not write again');
    reply = nativePanel(false);
    await run('load()');
    failNative = true;
    await get('mesh-native-enable').onclick();
    assert.match(toasts.at(-1)[0],/请先更新授权助手/);
    assert.equal(toasts.at(-1)[1],'danger');
    assert.match(get('mesh-native-status').textContent,/尚未启用/);
    assert.equal(nativeWrites.length,2,'failed action is not replayed');
    context.WeviarUI.confirm = async () => {
        reply = nativePanel(false);
        reply.mesh.members[0].incarnation = 'different-enrollment';
        await run('load()');
        return true;
    };
    await get('mesh-native-enable').onclick();
    assert.equal(nativeWrites.length,2,'do not enable a different enrollment after confirmation');
    reply = nativePanel(undefined);
    await run('load()');
    assert.equal(get('mesh-native-enable').disabled,true);
    await get('mesh-native-enable').onclick();
    assert.equal(nativeWrites.length,2,'unknown native state is not evidence of support');
    reply = {...beforeNative,mesh:{domain:null,members:[]}};
    await run('load()');
    assert.equal(get('mesh-native-panel').hidden,true);
    await get('mesh-native-enable').onclick();
    assert.equal(nativeWrites.length,2);
    context.WeviarUI.confirm = originalConfirm;
    fetchNodes = membershipFetch;
    reply = beforeNative;
    await run('load()');

    const managementTabs = get('management-tabs'), dialog = get('management-dialog');
    managementTabs.querySelectorAll = () => managementTabs.children;
    dialog.showModal = () => { dialog.open = true; };
    dialog.close = () => { dialog.open = false; dialog.onclose(); };
    context.document.createElement = () => Object.assign(element(), {isConnected: true});
    let timer, phase = 'queued', delayed;
    const operations = [];
    context.setTimeout = fn => { timer = fn; return fn; };
    context.clearTimeout = fn => { if (timer === fn) timer = null; };
    const idle = () => new Promise(resolve => setImmediate(resolve));
    fetchNodes = async (_url, options) => {
        const {operation} = JSON.parse(options.body);
        operations.push(operation);
        if (operation === 'codex-task-list' && delayed) await delayed;
        const jobs = [{id: 'sample', phase}];
        const data = {status: {name: 'fixture'}, 'agent-info': {agents: [], codex_owner_tasks: true},
            'codex-task-list': {jobs, total: 1}}[operation];
        return {ok: true, json: async () => data};
    };
    run("layout.selected='local';document.hidden=false");
    vm.runInContext(fs.readFileSync('management.js', 'utf8'), context);
    get('manage-device').onclick();
    await idle();
    managementTabs.children.find(b => b.textContent === 'Agent 状态').onclick();
    await idle();
    const tick = () => { const fn = timer; timer = null; return fn(); };
    assert.ok(flatten(get('management-body')).some(t => t?.includes('已排队')));
    context.document.hidden = true;
    await tick();
    assert.deepEqual(operations, ['status','agent-info','codex-task-list']);
    context.document.hidden = false;
    phase = 'complete';
    await tick();
    assert.ok(flatten(get('management-body')).some(t => t?.includes('已完成')));
    assert.equal(timer, null);
    assert.deepEqual(operations, ['status','agent-info','codex-task-list','codex-task-list']);
    phase = 'running';
    get('management-refresh').onclick();
    await idle();
    let resolveTask;
    delayed = new Promise(resolve => { resolveTask = resolve; });
    const late = tick();
    dialog.close();
    resolveTask();
    await late;
    assert.equal(timer, null);

    fetchNodes = async (_url, options) => {
        assert.equal(options.method, 'POST');
        assert.equal(options.headers['X-Workbench-Node'], 'token');
        assert.deepEqual(JSON.parse(options.body), {action: 'exit-node'});
        return {ok: false, status: 400, json: async () => ({error: '正在安装更新'})};
    };
    await get('exit-node').onclick();
    assert.deepEqual(toasts.at(-1), ['正在安装更新','danger']);
    assert.equal(get('exit-node').disabled, false);

    fetchNodes = async () => ({ok: true, json: async () => ({accepted: true})});
    await get('exit-node').onclick();
    assert.equal(get('node-workspace').hidden, true);
    assert.equal(get('exit-view').hidden, false);
    assert.equal(get('workspace-tabs').hidden, true);
    assert.equal(get('btn-open-cmd').hidden, true);
    assert.equal(get('exit-status').textContent, '正在停止本机服务…');
    fetchNodes = async () => ({ok: false, status: 503, json: async () => ({error: '暂不可用'})});
    await run('load()');
    assert.equal(get('exit-status').textContent, '正在停止本机服务…');
    fetchNodes = async () => { throw new TypeError('Network error'); };
    await run('load()');
    assert.match(get('exit-status').textContent, /本机服务已停止/);
    assert.equal(get('current-device').textContent, '本机已停止');
    context.document.hidden = false;
    let polled = false;
    fetchNodes = async () => {
        polled = true;
        throw new TypeError('Network error');
    };
    await run('update()');
    assert.equal(polled, false);
}

check().catch(error => { console.error(error); process.exitCode = 1; });

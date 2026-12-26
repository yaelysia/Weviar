const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

// 只模拟 nodes.js 和 management.js 用到的元素接口。
function element(tag = 'div') {
    return {
        tag, children: [], dataset: {}, textContent: '', className: '', classList: {toggle() {}, add() {}},
        style: {setProperty(name, value) { this[name] = value; }},
        append(...nodes) { this.children.push(...nodes); },
        after() {},
        replaceChildren(...nodes) { this.children = nodes; this.replacements = (this.replacements || 0) + 1; },
        setAttribute(name, value) { this[name] = value; },
        removeAttribute(name) { delete this[name]; },
        toggleAttribute(name, on) { if (on) this[name] = ''; else delete this[name]; },
        querySelector() { return null; },
        querySelectorAll() { return []; },
        addEventListener(name, listener) { this['on' + name] = listener; }
    };
}
const flatten = node => typeof node === 'string' ? [node] : [node.textContent, ...node.children.flatMap(flatten)];
const words = node => flatten(node).join(' ');

async function check() {
    const elements = new Map();
    function get(id) {
        if (!elements.has(id)) elements.set(id, element());
        return elements.get(id);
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
        document: {hidden: true, getElementById: get, createElement: element, addEventListener() {}, dispatchEvent() {}},
        location: {origin: 'http://localhost', hash: ''}, setInterval() {}, endpoint, performance, EventSource: EventStream,
        fetch: (...args) => fetchNodes(...args), TypeError, TextDecoder, atob: globalThis.atob, WeviarUI: {...require('../console-ui.js'), confirm: async () => true, setCommands() {}, toast: (...args) => toasts.push(args),
            icon: name => element('svg ' + name), thread: () => element('thread'), color: () => '', registerDevices() {}, hand: () => null, assistantReady: () => false,
            state(label, tone) { const node = element('state'); node.textContent = label; node.dataset.tone = tone; return node; },
            dev(id, name) { const node = element('dev'); node.textContent = name; return node; }, meter: () => element('meter'), side: {key: null, close() {}}}
    });
    vm.runInContext(fs.readFileSync('nodes.js', 'utf8'), context);
    const run = script => vm.runInContext(script, context);
    const disks = `[{path:'/',filesystem:'overlay',total:100,available:40},
        {path:'/snap/pkg',filesystem:'squashfs',total:100,available:0},
        {path:'/srv/data',filesystem:'xfs',total:100,available:5}]`;
    assert.equal(run(`mainDisks({disks:${disks}}).map(d => d.path).join(',')`), '/,/srv/data');
    assert.equal(run(`fullestDisk({disks:${disks}}).path`), '/srv/data');
    assert.equal(run(`fullestDisk({disks:${disks}.slice(0,2)}).path`), '/');
    const code = 'wevia-join-v1.' + Buffer.from(JSON.stringify({profile: {name:'新设备',endpoint}})).toString('base64url');
    get('mesh-application').value = code;
    assert.equal(run('previewApplication().endpoint'), endpoint);
    get('mesh-application').value = 'not a code';
    assert.equal(run('previewApplication()'), undefined);
    await run('load()');
    run('selectDevice(endpoint)');
    assert.equal(get('device-title').textContent, '工作机');
    assert.equal(get('devices').children.filter(row => row.className.includes('device-button')).length, 2);
    assert.equal(get('device-one').hidden, false);
    assert.equal(get('device-terminal').hidden, false, '还没有检查过的成员也可以直接尝试打开终端');
    assert.equal(get('device-check').hidden, false);
    assert.equal(run('canOpenClaude({endpoint,result:{node:{capabilities:[]}}})'), false);
    assert.equal(run('canOpenClaude({endpoint,result:{node:{capabilities:["agent.claude-code.console"]}}})'), true);

    // Open from the phone header. A protected image must leave the tree usable.
    const beforePhone = reply, beforeFetch = fetchNodes;
    vm.runInContext(fs.readFileSync('android-control.js', 'utf8'), context);
    get('android-control-dialog').showModal = function () { this.open = true; };
    get('android-control-dialog').close = function () { this.open = false; };
    get('android-image').removeAttribute = function (name) { delete this[name]; };
    reply = {...reply, peers:[{endpoint, connection:'phone', last_checked:new Date().toISOString(), result:{node:{capabilities:['android.screen.inspect']}}}]};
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
    assert.ok(words(get('resource-detail')).includes('Fixture CPU'));
    assert.ok(words(get('resource-detail')).includes('未取得显卡信息'));
    for (const [status, expected] of [['complete', '没有独立显卡'], ['unavailable', '未取得显卡信息'], ['partial', '未取得显卡信息']]) {
        reply.peers[0].last_resources = {...sampled, gpu_status: status, gpu_sampled_at: sampled.sampled_at - 100};
        await run('load()');
        assert.ok(words(get('resource-detail')).includes(expected));
    }
    reply.peers[0].last_resources = sampled;
    await run('load()');
    assert.ok(get('device-sample-time').textContent.includes('刚刚更新'), '过期设备的旧采样写明时间');
    assert.ok(words(get('device-disks')).includes('/data'));
    assert.equal(get('devices-all').hidden, true);
    run('activate(DEVICE)');
    assert.equal(get('devices-all').hidden, false);
    assert.equal(get('device-one').hidden, true);
    const table = () => get('overview-devices').children[0];
    const cells = () => table().children[1].children.map(row => row.children);
    assert.equal(cells().length, 2);
    const checked = {...reply.peers[0], last_checked: new Date().toISOString(), last_seen: new Date().toISOString()};
    const expired = {...sampled, sampled_at: sampled.sampled_at - 61};
    reply = {...reply, peers: [{...checked, result: {node: {version: '0.8.25'}, resources: expired}}]};
    await run('load()');
    assert.ok(words(table()).includes('等待资源数据'), '过期采样不能当成当前数据');
    assert.ok(get('summary').textContent.includes('2 台设备在线'));
    reply = {...reply, peers: [{...checked, result: {node: {version: '0.8.25'}, resources: sampled}}]};
    await run('load()');
    assert.ok(!words(table()).includes('等待资源数据'));
    const overviewTable = table(), before = cells().map(row => row.map(cell => cell.replacements));
    reply = {...reply, local_resources: {...sampled, sampled_at: sampled.sampled_at + .5}};
    await run('load()');
    assert.equal(table(), overviewTable);
    assert.deepEqual(cells().map(row => row.map(cell => cell.replacements)), before, '数值没有变化就不重画');
    reply = {...reply, local_resources: {...reply.local_resources, cpu: {...sampled.cpu, percent: 26}}};
    await run('load()');
    assert.equal(table(), overviewTable);
    assert.deepEqual(cells().flatMap((row, r) => row.map((cell, c) => cell.replacements - (before[r][c] || 0))),
        cells().flatMap((row, r) => row.map((_, c) => r === 0 && c === 2 ? 1 : 0)), '只重画 CPU 一格');
    reply = {...reply, local_resources: {...sampled, memory: {available: 0}, gpus: [{name: 'Fixture GPU', memory: {available: 0}}]}};
    await run('load()');
    assert.equal(words(cells()[0][3]).trim(), '0 B');
    assert.equal(words(cells()[0][4]).trim(), '0 B', '可用量为 0 不等于没有数据');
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

    run('document.hidden = false; activate(HOME); startPanelEvents()');
    assert.equal(eventStream.url, '/api/nodes-events');
    let fallbackReads = 0;
    context.storageView.refreshTransferSummary = async () => {
        fallbackReads++;
        return [{phase:'running',speed:2048}];
    };
    await run('update()');
    assert.equal(fallbackReads, 1);
    assert.equal(get('activity-count').textContent, '1');
    let finishFallback;
    context.storageView.refreshTransferSummary = () => new Promise(resolve => { finishFallback = resolve; });
    const pendingFallback = run('update()');
    eventStream.send('snapshot', {...reply, storage_status: {jobs: []}});
    finishFallback([{phase:'running',speed:4096}]);
    await pendingFallback;
    assert.equal(get('activity-count').hidden, true, '推送恢复后不再使用轮询结果');
    assert.equal(run('fallbackJobs'), null);
    eventStream.send('patch', {storage_status: {jobs: [{phase:'running',speed:1024}]}});
    assert.equal(get('activity-count').hidden, false);
    assert.equal(get('activity-count').textContent, '1');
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
    const servicePage = () => { run("renderLocal('node')"); return get('local-service').hidden; };
    assert.equal(servicePage(), true);
    reply = {...reply, can_exit: true, csrf: 'token'};
    await run('load()');
    assert.equal(servicePage(), false);
    const originalPanel = reply;
    reply = {...reply, autostart: {enabled: true}};
    await run('load()');
    run("renderLocal('node')");
    assert.equal(get('autostart-row').hidden, false);
    assert.equal(get('autostart-toggle')['aria-checked'], 'true');
    reply = originalPanel;
    await run('load()');
    run("renderLocal('node')");
    assert.equal(get('autostart-row').hidden, true, '不支持登录启动的平台不显示开关');
    assert.equal(get('local-service').hidden, false);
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
    const conflicts=get('members').children.slice(-2);
    assert.equal(conflicts.length,2);
    assert.ok(words(conflicts[0]).includes('签名身份 ' + conflictOne.member));
    assert.ok(words(conflicts[1]).includes('签名身份 ' + conflictTwo.member));
    const conflictButtons = conflicts[1].children.filter(node => node.tag === 'button');
    assert.equal(conflictButtons.length,1);
    await conflictButtons[0].onclick();
    await settled();
    assert.deepEqual(membershipWrites.pop(),{action:'mesh-retire',endpoint:gossip,member:conflictTwo.member,incarnation:conflictTwo.incarnation});
    reply = {...reply, mesh:{...mesh, domain:null, conflicted:true}};
    await run('load()');
    assert.equal(get('mesh-enroll').hidden,true);
    assert.match(get('mesh-domain').textContent,/身份有冲突/);
    reply = originalPanel;
    await run('load()');
    await get('mesh-leave').onclick();
    await settled();
    assert.deepEqual(membershipWrites.pop(), {action:'mesh-leave'});
    assert.equal(get('node-workspace').hidden === true, false);
    assert.equal(get('mesh-enroll').hidden,false);
    assert.match(get('mesh-propagation').textContent,/退出通知/);
    assert.equal(get('mesh-leave-row').hidden,true);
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
    assert.equal(get('main-nav').dataset.exited, 'true');
    assert.equal(get('exit-status').textContent, '正在停止本机的织域…');
    fetchNodes = async () => ({ok: false, status: 503, json: async () => ({error: '暂不可用'})});
    await run('load()');
    assert.equal(get('exit-status').textContent, '正在停止本机的织域…');
    fetchNodes = async () => { throw new TypeError('Network error'); };
    await run('load()');
    assert.match(get('exit-status').textContent, /本机的织域已停止/);
    assert.equal(get('host-name').textContent, '本机已停止');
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

// Exercise the production draft store with two independent tab snapshots.
{
    const source=fs.readFileSync('agents.js','utf8');
    const body=source.slice(source.indexOf("const DRAFTS="),source.indexOf('const recoveries='));
    const store=new Map(), warnings=[];
    const storage={getItem:k=>store.get(k)??null,setItem:(k,v)=>store.set(k,v),removeItem:k=>store.delete(k)};
    const tab=Function("localStorage","WeviarUI","page","ui",body+"\nreturn {readDraft,draftKey,remember,files}");
    const a={target:{device:'A'},provider:'codex',dir:'project',files:['a.txt']};
    const b={...a,provider:'claude',files:[]};
    const text={value:'x'.repeat(32000)+'🧶请勿提交'}, other={value:'另一个草稿'};
    const open=(p,input)=>tab(storage,{toast:s=>warnings.push(s)},p,()=>input);
    const x=open(a,text), y=open(b,other), key=x.draftKey(a);
    assert.notEqual(key,x.draftKey({...a,dir:'other'}));
    assert.notEqual(key,x.draftKey({...a,target:{device:'B'}}));
    x.readDraft(key);y.readDraft(y.draftKey(b));
    x.remember();y.remember();
    assert.equal(x.files.get(x.draftKey(b)),undefined);
    assert.equal(y.readDraft(key),text.value);
    assert.equal(x.readDraft(x.draftKey(b)),other.value);
    const z=open(a,other);
    z.readDraft(key);text.value+='。';x.remember();z.remember();
    assert.equal(warnings.length,1);
    assert.equal(y.readDraft(key),text.value);
    assert.equal(z.readDraft(key),other.value);
}

// An obsolete deep link must not read or redirect to another conversation.
async function checkMessages(){
    function el(){return {hidden:false,open:false,isConnected:true,scrollTop:0,scrollHeight:100,clientHeight:100,
    classList:{toggle(){}},addEventListener(){},removeAttribute(){},getBoundingClientRect(){return {width:300,top:5,bottom:30}},
    dataset:{},lastElementChild:{},querySelector:el,focus(){},setAttribute(){},toggleAttribute(){},append(){},replaceChildren(){}}}
    const nodes=new Map(), routes=[], requests=[], buttons=new Map();
    let olderReads=0, confirmed=false, releasePage, waitForPoll, releasePoll;
    const ctx={
    document:{getElementById(k){if(!nodes.has(k))nodes.set(k,el());return nodes.get(k)},hidden:false,addEventListener(){}},
    WeviarUI:{make:el,icon:el,dev:el,when:()=>'',stamp:()=>'',thread:el},link:el,btn:el,create:el,button(label,click){buttons.set(label,click);return el()},setCurrent(){},innerHeight:800,ResizeObserver:class{observe(){}},MESSAGES:'messages',trail(page,path){routes.push(path)},setTimeout(){},clearTimeout(){}};
    const createMessages=Function(...Object.keys(ctx),fs.readFileSync('messages.js','utf8')+';return createMessages;')(...Object.values(ctx));
    const member={endpoint:'A',member:'current',incarnation:'new'};
    const other={endpoint:'B',member:'other',incarnation:'new'};
    const page=createMessages(async body=>{
        if (body.before?.id==='old') {
            await new Promise(resolve=>{releasePage=resolve;});
            return {owner:{endpoint:'self'},messages:[{peer:member,id:'oldest',time:0,item:{kind:'text',text:'oldest'},
                incoming:false,delivery:'received',read:true}]};
        }
        if (body.before) {
            olderReads++;
            assert.deepEqual(body.before,{time:10,id:'unread-A'});
            return {owner:{endpoint:'self'},messages:[{peer:member,id:'old',time:1,item:{kind:'text',text:'old'},
                incoming:false,delivery:confirmed?'received':'unknown',read:confirmed}]};
        }
        if (body.action==='messages-receipt') { assert.equal(body.request_id,'old'); confirmed=true; return {}; }
        if (body.if_revision==='v1') {
            if (waitForPoll) await new Promise(resolve=>{releasePoll=resolve;});
            return {unchanged:true};
        }
        if (body.action==='messages-list') return {owner:{endpoint:'self'},enabled:true,revision:'v1',threads:[{peer:member,total:3,unread:1}],
            peers:[{id:'A',connection:'fixture',name:'target',member},{id:'B',connection:'fixture',name:'other',member:other}],
            messages:[{peer:member,id:'unread-A',time:10,item:{kind:'text',text:'hello'},incoming:true,read:false}]};
        requests.push(body);
        return {read:true};
    });
    page.visible(true);
    page.visit(['removed']);
    await new Promise(r=>setImmediate(r));
    page.visit(['A','previous']);
    await new Promise(r=>setImmediate(r));
    assert.deepEqual(routes,[]);
    assert.deepEqual(requests,[]);
    assert.equal(nodes.get('messages-compose').hidden,true);
    page.visit(['A']);
    await new Promise(r=>setImmediate(r));
    assert.equal(requests.length,1);
    assert.equal(requests[0].action,'messages-read');
    const input=nodes.get('messages-input'),send=nodes.get('messages-send');
    input.value='" '.repeat(23000);input.oninput();
    assert.equal(send.disabled,true);
    input.value='a'.repeat(40000);input.oninput();
    assert.equal(send.disabled,false);
    await buttons.get('查看更早的消息')();
    const check=buttons.get('核对结果');
    const deeper=buttons.get('查看更早的消息')();
    buttons.clear();
    await check();
    assert.equal(olderReads,2);
    assert.equal(buttons.has('核对结果'),false);
    assert.equal(buttons.has('返回最新消息'),true);
    // Refreshing a receipt on this page must not cancel the next page.
    buttons.clear();
    releasePage();
    await deeper;
    assert.equal(buttons.has('返回最新消息'),true);
    assert.equal(buttons.has('查看更早的消息'),false);
    // Selecting from the device page clears the previous DOM while a
    // conditional poll can still be in flight. This fixture has no timers.
    waitForPoll=true;
    nodes.get('messages-refresh').onclick();
    page.visible(false);
    page.select(other);
    page.visible(true);
    releasePoll();
    await new Promise(r=>setImmediate(r));
    assert.equal(input.placeholder,'发给 other');
    assert.equal(nodes.get('messages-compose').hidden,false);
}
checkMessages().catch(e=>{console.error(e);process.exitCode=1;});

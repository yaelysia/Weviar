const assert = require('node:assert/strict');
const {spawnSync} = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {pathToFileURL} = require('node:url');
const test = require('node:test');

// Run the shipped page and scripts in a browser, replacing only the network boundary.
async function exerciseExplorer() {
    const byId = id => document.getElementById('storage-' + id);
    const textButton = (root, text) => [...root.querySelectorAll('button')].find(b => b.textContent.trim() === text);
    const check = (condition, message) => { if (!condition) throw new Error(message); };
    const tick = (ms = 0) => new Promise(resolve => setTimeout(resolve, ms));
    async function waitFor(condition, message) {
        for (let i = 0; i < 100; i++) {
            if (condition()) return;
            await tick(10);
        }
        throw new Error(message);
    }
    const source = {id: 'local', kind: 'local', name: '本机', path: '/home', status: 'online', roots: ['/'],
        shortcuts: [{id: 'work', name: '工作目录', path: '/work'}]};
    const remote = {id: 'remote/drive', kind: 'remote', name: '云盘', path: '', status: 'configured'};
    const warmRemote = {...remote, id: 'remote/warm', name: '已缓存云盘'};
    const calls = [], polls = [];
    const cursor = {view: 'token', directory: false, name: 'needle1.txt', value: 1};
    let releaseOldBrowse, releaseSlowSearch, releaseCapacity, releaseReturn, holdReturn = false, available = true, peer = null, copyNumber = 0;
    let rejectCopy = '', rejectCapacity = '', holdPolicy = false, releasePolicy;
    let publishBeforeCopyReply;
    const detailReplies = [];
    let cloudQuota = {used: 1024, free: 0};
    const capacitySnapshots = {
        drive: {value: {quota: {free: 2048}, sampled_at: Date.now()/1000}, ttl_ms: 0},
        warm: {value: {quota: {free: 8192}, sampled_at: Date.now()/1000}, ttl_ms: 90000}
    };
    let panelDevices = [source];
    let managementPeers = [], localCapabilities = [];
    const distributionJobs = new Map();
    const installed = new Map([['local', '0.8.14'], ['update-peer', '0.8.14'], ['current-peer', '0.8.15']]);
    const installing = new Set();
    const updateTrace = [];
    let cloudPolicy = {upload_limit: null, download_limit: null, upload_day_limit: null, download_day_limit: null,
        upload_rate: null, download_rate: null, zone: 'UTC+05:45', reset: '00:00'};
    function listing(location, name, next = null) {
        const path = location.path;
        return {path, connection: location.connection, parent: '/', breadcrumbs: [{name: path || '云盘', path}], total: 250, matched: 2,
            entries: [{name, path: (path || '') + '/' + name, directory: false, size: 1, type: 'txt'}], next};
    }
    window.fetch = async (url, options) => {
        check(url === '/api/nodes', 'Unexpected API URL: ' + url);
        let data;
        if (!options.body) {
            data = {local: {name: '本机', platform: 'linux', capabilities:localCapabilities}, local_resources: {sampled_at: Date.now()/1000,
                cpu: {logical: 8, percent: 25}, memory: {total: 2048, used: 1024, available: 1024}, gpus: [],
                disks: [{path: '/', total: 4096, used: 1024, available: 3072}]},
                csrf: 'fixture', peers: managementPeers, directory: [], storage_devices: panelDevices};
        } else {
            check(options.method === 'POST' && options.headers['X-Workbench-Node'] === 'fixture', 'Missing node API headers');
            const payload = JSON.parse(options.body);
            const {action, location} = payload;
            calls.push(payload);
            if (action === 'refresh') data = {};
            else if (action === 'update-catalog') data = {latest: payload.version || '0.8.15', targets: ['linux-x86_64']};
            else if (action === 'update-distribute') {
                check(payload.provider === 'local' && payload.endpoint === 'update-peer' &&
                    payload.connection === 'update-peer' && /^[a-f0-9]{32}$/.test(payload.request_id),
                    'Member update lost its original target, provider or request identity');
                check(!distributionJobs.has(payload.request_id), 'Member update submitted twice');
                distributionJobs.set(payload.request_id,{target:payload.endpoint,version:payload.version,reads:0});
                updateTrace.push('distribute ' + payload.endpoint);
                data={accepted:true,request_id:payload.request_id,phase:'queued'};
            }
            else if (action === 'update-distribution-status') {
                const job=distributionJobs.get(payload.request_id);
                check(job,'Status did not refer to the original provider task');
                if(++job.reads===1)data={phase:'transferring',message:'安装包传输中'};
                else {
                    if(job.reads===2){installed.set(job.target,job.version);updateTrace.push('delivered '+job.target);}
                    data={phase:'complete'};
                }
            }
            else if (action === 'node-manage') {
                const {endpoint, operation, params} = payload;
                if (operation === 'update-install') {
                    check(installed.get(endpoint) === '0.8.14' && params.version === '0.8.15', 'Wrong installation target or version');
                    updateTrace.push('install ' + endpoint);
                    installing.add(endpoint);
                    data = {accepted: true};
                } else {
                    check(operation === 'status', 'Batch check asked an individual node to query GitHub');
                    if (installing.delete(endpoint)) {
                        installed.set(endpoint, '0.8.15');
                        updateTrace.push('complete ' + endpoint);
                    }
                    const capabilities=endpoint==='local'?localCapabilities:
                        managementPeers.find(p=>p.endpoint===endpoint)?.result.node.capabilities;
                    data = {version: installed.get(endpoint), arch: 'linux-x86_64', capabilities, updating: false, update: {}};
                }
            }
            else if (action === 'storage-sources') data = {sources: [source, ...(peer ? [peer] : []), remote, warmRemote], available,
                warning: available ? '' : '当前设备未提供存储功能'};
            else if (action === 'storage-cloud-summary') {
                const row = {name: 'drive', policy: cloudPolicy, history: [{date: '12/07', upload: 1024, download: 2048}],
                    usage: {upload: {bytes: 1024, today: 1024, speed: 0, running: false,
                        remaining: cloudPolicy.upload_limit == null ? null : cloudPolicy.upload_limit - 1024,
                        day_remaining: cloudPolicy.upload_day_limit == null ? null : cloudPolicy.upload_day_limit - 1024},
                        download: {bytes: 2048, today: 2048, speed: 0, running: false, remaining: null, day_remaining: null}}};
                data = {remotes: [row, {...row, name: 'warm'}], capacities: capacitySnapshots};
            }
            else if (action === 'storage-cloud-capacity') {
                const name = payload.remote;
                if (rejectCapacity && name === 'drive') return new Response(JSON.stringify({error: rejectCapacity}), {status: 500});
                if (name === 'drive' && !releaseCapacity) await new Promise(resolve => { releaseCapacity = resolve; });
                data = {quota: name === 'drive' ? cloudQuota : {free: 8192}, sampled_at: Date.now()/1000};
                capacitySnapshots[name] = {value: data, ttl_ms: 120000};
            }
            else if (action === 'storage-cloud-policy') {
                if (holdPolicy) await new Promise(resolve => { releasePolicy = resolve; });
                cloudPolicy = payload.policy; data = {accepted: true};
            }
            else if (action === 'storage-status') data = await new Promise(resolve => polls.push(resolve));
            else if (action === 'storage-copy') {
                if (rejectCopy) return new Response(JSON.stringify({error: rejectCopy}), {status: 400});
                publishBeforeCopyReply?.();
                data = {job: ++copyNumber === 1 ? 'new' : 'new' + copyNumber};
            }
            else if (action === 'storage-cancel') data = {accepted: true};
            else if (action === 'storage-results') data = await new Promise(resolve => detailReplies.push(resolve));
            else if (action === 'storage-browse') {
                if (location.path === '/home') await new Promise(resolve => { releaseOldBrowse = resolve; });
                if (location.path === '/work' && holdReturn) await new Promise(resolve => { releaseReturn = resolve; });
                if (payload.query === 'slow-first') await new Promise(resolve => { releaseSlowSearch = resolve; });
                const searching = payload.query === 'needle';
                const name = searching ? (payload.after ? 'needle2.txt' : 'needle1.txt') : 'sample.txt';
                data = listing(location, name, searching && !payload.after ? cursor : null);
                if (location.source.startsWith('peer/')) {
                    data.entries = [{name: 'docs', path: '/docs', directory: true}];
                }
                if (location.source === remote.id) {
                    data.entries[0].path_error = '此位置有多个同名项目，请先重命名。';
                    data.entries.push({...data.entries[0], size: 99});
                } else if (searching) data.entries[0].object_id = 'object-2';
            } else throw new Error('Unexpected operation: ' + action);
        }
        return new Response(JSON.stringify(data));
    };
    await new Promise(resolve => document.addEventListener('DOMContentLoaded', resolve, {once: true}));
    const visit = key => document.querySelector('#main-nav [data-key=' + key + ']').click();
    const toasts = () => document.getElementById('toast-stack').textContent;
    await waitFor(() => !document.getElementById('home-view').hidden, 'No node snapshot');
    visit('storage');
    await waitFor(() => releaseOldBrowse && polls.length, 'Initial requests missing');
    textButton(byId('rail'), '工作目录').click();
    const panes = () => [...byId('panes').querySelectorAll('.fx-pane')];
    const row = (pane, name) => [...pane.querySelectorAll('[role="option"]')].find(el => (el.querySelector('.fx-name') || el).textContent === name);
    const foot = pane => pane.querySelector('.fx-foot').textContent;
    const refreshing = pane => !pane.querySelector('.fx-foot .fx-late').hidden;
    await waitFor(() => row(panes()[0], 'sample.txt'), 'New navigation waited for the obsolete directory');
    check(calls.filter(c => c.action === 'storage-browse').length === 2, 'Latest navigation did not overtake the old read');
    releaseOldBrowse();
    await tick();
    check(byId('rail').textContent.includes('剩 3 KiB') && foot(panes()[0]).includes('剩 3 KiB，共 4 KiB'), 'Volume capacity missing from storage navigation or current directory');
    check(row(panes()[0], 'sample.txt').dataset.path === '/work/sample.txt', 'A stale browse replaced the current directory');
    const initialReads = calls.filter(c => c.action === 'storage-browse').length;
    byId('viewBtn').click();
    check(row(panes()[0], 'sample.txt').classList.contains('fx-card') && panes()[0].querySelector('.fx-head').hidden, 'Grid switch did not render cards');
    byId('viewBtn').click();
    check(!panes()[0].querySelector('.fx-head').hidden && panes()[0].querySelector('.fx-head [data-field=modified]') && calls.filter(c => c.action === 'storage-browse').length === initialReads,
        'Switching presentation refetched the directory or lost the modified column');
    holdReturn = true;
    byId('newTab').click();
    check(byId('tabs').children.length === 2 && row(panes()[0], 'sample.txt'),
        'Cached directory did not render synchronously before its request completed');
    check(refreshing(panes()[0]), 'Cached page is not marked as refreshing');
    row(panes()[0], 'sample.txt').click();
    check(byId('copyBtn').disabled, 'A cached page allowed a copy before verification');
    await waitFor(() => releaseReturn, 'Background refresh did not start');
    holdReturn = false; releaseReturn();
    await waitFor(() => !byId('copyBtn').disabled, 'Identical readback lost the selection or failed to unlock copying');
    byId('tabs').querySelector('[data-on] .fx-x').click();
    check(byId('tabs').children.length === 1 && panes().length === 1, 'Closing a tab did not restore the original pane');

    byId('splitBtn').click();
    await waitFor(() => panes().length === 2 && row(panes()[1], 'sample.txt'), 'Second pane did not load');
    const [left, right] = panes();
    await waitFor(() => releaseCapacity && byId('rail').textContent.includes('剩 8 KiB'), 'Initial summary did not hydrate cached cloud capacities');
    check(foot(right).includes('剩 2 KiB') && foot(right).includes('上次读到'), 'Expired capacity was cleared before its probe completed');
    check(!calls.some(c => c.action === 'storage-cloud-capacity' && c.remote === 'warm'), 'Fresh capacity triggered an individual probe');
    const browsesBeforeCapacity = calls.filter(c => c.action === 'storage-browse').length;
    await refreshCloud(true);
    check(calls.filter(c => c.action === 'storage-cloud-capacity' && c.remote === 'drive').length === 1,
        'An explicit refresh started a duplicate capacity probe');
    releaseCapacity();
    await waitFor(() => calls.filter(c => c.action === 'storage-cloud-capacity' && c.remote === 'drive').length === 2,
        'An explicit refresh during a pending capacity probe was discarded');
    await waitFor(() => byId('rail').textContent.includes('剩 0 B') &&
        foot(right).includes('剩 0 B'), 'Late capacity response did not update the cloud rail and open directory');
    check(calls.filter(c => c.action === 'storage-browse').length === browsesBeforeCapacity, 'Cloud capacity update rescanned the directory');
    check(!byId('crossCopy').hidden && byId('crossCopy').disabled && byId('limits').hidden, 'Cross-pane copy or cloud limits were offered before a selection');
    right.querySelector('.fx-list').focus();
    const cloudLocation = byId('rail').querySelector('[data-source="remote/drive"]');
    check(cloudLocation.getAttribute('aria-current') === 'location' && !byId('limits').hidden, 'Focusing the cloud pane did not move the location and its commands');
    const narrow = matchMedia('(max-width: 640px)').matches;
    if (narrow) byId('tree').click();
    cloudLocation.focus();
    storageView.setCloudRows(cloudData.remotes.map(cloud => ({...cloud, usage: {...cloud.usage,
        upload: {...cloud.usage.upload, speed: 2048}}})));
    check(cloudLocation.isConnected && document.activeElement === cloudLocation,
        'An unrelated transfer speed update rebuilt the storage rail');
    storageView.setCloudRows(cloudData.remotes);
    byId('limits').click();
    check(document.getElementById('cloud-policy-dialog').open, 'Pane quota shortcut did not target its cloud');
    document.getElementById('cloud-policy-cancel').click();
    const duplicates = right.querySelectorAll('[role="option"]');
    duplicates[1].click();
    check(right.querySelectorAll('[aria-selected="true"]').length === 1 && duplicates[1].getAttribute('aria-selected') === 'true',
        'Selecting one duplicate name selected multiple rows');
    check(byId('copyBtn').disabled && byId('crossCopy').disabled && toasts().includes('同名'),
        'A duplicate object was offered for a path-based copy');
    const leftRect = left.getBoundingClientRect(), rightRect = right.getBoundingClientRect();
    check(leftRect.width > 0 && rightRect.width > 0 && (narrow
        ? rightRect.top >= leftRect.bottom - 1 && Math.abs(rightRect.left - leftRect.left) <= 1
        : rightRect.left >= leftRect.right - 1 && Math.abs(rightRect.top - leftRect.top) <= 1),
        'Split panes do not fit the current viewport');
    check(document.documentElement.scrollWidth <= innerWidth + 1 && left.querySelector('.fx-list').clientHeight > 0,
        'Storage controls overflow the viewport or hide the file area');
    const search = left.querySelector('input[type="search"]');
    const browseCalls = () => calls.filter(c => c.action === 'storage-browse');
    left.querySelector('[aria-label="刷新"]').click();
    await waitFor(() => browseCalls().at(-1).refresh && row(left, 'sample.txt'), 'Refresh did not request a fresh listing');
    search.value = 'slow-first';
    search.dispatchEvent(new Event('input', {bubbles: true}));
    await waitFor(() => releaseSlowSearch, 'Slow search did not start');
    const before = calls.filter(c => c.action === 'storage-browse').length;
    for (const value of ['superseded', 'needle']) {
        search.value = value;
        search.dispatchEvent(new Event('input', {bubbles: true}));
        await tick(20);
    }
    await waitFor(() => row(left, 'needle1.txt'), 'Latest search waited for the slow obsolete search');
    check(calls.filter(c => c.action === 'storage-browse').length === before + 1, 'Obsolete searches accumulated');
    releaseSlowSearch();
    await tick();
    check(!calls.some(c => c.query === 'superseded'), 'An obsolete pending search was executed');
    check(foot(left).includes('匹配 2 项，共 250 项'), 'Missing server counts');
    textButton(left, '下一页').click();
    await waitFor(() => row(left, 'needle2.txt'), 'Second page did not load');
    const page = calls.filter(c => c.action === 'storage-browse').at(-1);
    check(page.query === 'needle' && page.location.path === '/work' && page.sort === 'name' && page.order === 'asc'
        && !page.refresh && JSON.stringify(page.after) === JSON.stringify(cursor), 'Search or pagination contract was lost');
    check(row(right, 'sample.txt'), 'Left navigation changed the destination pane');

    row(left, 'needle2.txt').click();
    check(!byId('crossCopy').disabled && byId('crossCopy').title === '复制到右栏',
        'Source selection did not expose the directional action');
    byId('copyBtn').click();
    check(!byId('clipboard').hidden && !calls.some(c => c.action === 'storage-copy'), 'Selecting Copy should only fill the clipboard');
    byId('crossCopy').click();
    await waitFor(() => polls.length >= 2, 'New transfer was not polled');
    // 窄屏的侧栏会盖住文件，不自动打开，只提示一句。
    await waitFor(() => (WeviarUI.side.key === 'activity') === !narrow, 'The accepted copy did not follow the available width');
    if (narrow) {
        check(toasts().includes('已开始复制 needle2.txt'), 'A narrow page did not say where to find the copy');
        document.getElementById('open-activity').click();
    }
    const side = document.getElementById('side'), sideRect = side.getBoundingClientRect();
    check(!side.hidden && sideRect.left >= -1 && sideRect.right <= innerWidth + 1 && document.documentElement.scrollWidth <= innerWidth + 1,
        'Background activity extends outside the page');
    const jobRow = (name, state = '') => [...side.querySelectorAll('.job')].find(el => el.querySelector('b').textContent === '复制 ' + name &&
        el.querySelector('.state').textContent.includes(state));
    const running = () => [...side.querySelectorAll('.job .state')].filter(el => el.dataset.tone === 'busy' && el.closest('.job').querySelector('.strand')).length;
    const copies = calls.filter(c => c.action === 'storage-copy');
    check(copies.length === 1 && copies[0].source.source === 'local' && copies[0].source.path === '/work/needle2.txt'
        && copies[0].source.object_id === 'object-2'
        && copies[0].destination.source === remote.id && copies[0].destination.path === '' && copies[0].directory === false,
    'Copy did not preserve the backend source and destination');
    polls[0]({jobs: []});
    await tick();
    // 没确认的复制挡住下一次提交，旧的轮询和缓冲的推送都不能放行。
    byId('crossCopy').click();
    check(!toasts().includes('查不到') && jobRow('needle2.txt', '排队中'), 'An old poll finished the new copy');
    storageView.setStatusStream(true);
    storageView.receiveStatus({jobs: []});
    check(calls.filter(c => c.action === 'storage-copy').length === 1 && !toasts().includes('查不到'), 'A buffered stream frame unlocked an unconfirmed copy');
    textButton(jobRow('needle2.txt', '排队中'), '取消排队').click();
    const missingRead = polls.at(-1);
    storageView.receiveStatus({jobs: []});
    check(polls.at(-1) === missingRead, 'Repeated buffered frames kept restarting the same readback');
    storageView.receiveStatus({jobs: [{id: 'other', phase: 'complete', name: 'other', target: '/a'},
        {id: 'new', phase: 'cancelled', name: 'needle2.txt', target: '/b'}]});
    missingRead({jobs: []});
    await waitFor(() => toasts().includes('已停止复制 needle2.txt'), 'Missing terminal state for the selected job');
    storageView.receiveStatus({jobs: [{id: 'new', phase: 'running', name: 'needle2.txt'}]});
    check(jobRow('needle2.txt', '已停止') && !running(), 'A buffered frame revived a cancelled transfer');
    storageView.setStatusStream(false);

    // The existing node snapshot refresh updates the rail and revokes old
    // file references, without polling Rclone configuration on every probe.
    const nav = name => [...byId('rail').querySelectorAll('.fx-loc')]
        .find(item => item.querySelector('.grow').textContent === name);
    peer = {id: 'peer/' + 'a'.repeat(64), kind: 'peer', name: '远端设备',
        path: '/', roots: ['/'], status: 'online', connection: 'alice'};
    panelDevices = [source, peer];
    const sourceCalls = calls.filter(c => c.action === 'storage-sources').length;
    await load();
    check(nav('远端设备'), 'The paired device did not appear after the node refresh');
    nav('远端设备').dispatchEvent(new Event('pointerenter'));
    await waitFor(() => calls.some(c => c.action === 'storage-browse' && c.location.source === peer.id),
        'Hover did not prefetch the peer root');
    await tick();
    nav('远端设备').click();
    check(row(panes()[0], 'docs'), 'Prefetched peer root did not render on click');
    await waitFor(() => !refreshing(panes()[0]), 'Peer refresh did not finish');
    check(calls.filter(c => c.action === 'storage-browse').at(-1).location.connection === 'alice', 'Peer browse was not bound');
    row(panes()[0], 'docs').click();
    byId('copyBtn').click();
    const beforeRename = calls.filter(c => c.action === 'storage-browse').length;
    peer = {...peer, name: '远端新名称', status: 'offline'};
    panelDevices = [source, peer];
    await load();
    check(nav('远端新名称').disabled && !byId('clipboard').hidden
        && row(panes()[0], 'docs').getAttribute('aria-selected') === 'true', 'A metadata-only refresh lost the selection or status');
    check(calls.filter(c => c.action === 'storage-browse').length === beforeRename, 'Metadata-only refresh scanned the directory');
    peer = {...peer, status: 'online', connection: 'bob'};
    panelDevices = [source, peer];
    await load();
    await waitFor(() => row(panes()[0], 'docs'), 'New pairing was not browsed');
    check(byId('clipboard').hidden && byId('pasteBtn').disabled && byId('copyBtn').disabled
        && panes()[0].querySelector('[aria-label="后退"]').disabled, 'Old pairing references or history survived');
    check(calls.filter(c => c.action === 'storage-browse').at(-1).location.connection === 'bob', 'Browse reused the old pairing');
    row(panes()[0], 'docs').click();
    byId('copyBtn').click();
    nav('工作目录').click();
    await waitFor(() => row(panes()[0], 'sample.txt') && !refreshing(panes()[0]), 'Return to local folder failed');
    const docsJob = {id: 'new2', phase: 'running', name: 'docs', target: '/work/docs', directory: true,
        stage: 'materialize', bytes: 3, total: 8};
    storageView.setStatusStream(true);
    publishBeforeCopyReply = () => storageView.receiveStatus({jobs: [docsJob]});
    byId('pasteBtn').click();
    await waitFor(() => calls.filter(c => c.action === 'storage-copy').length === 2, 'Paste did not submit a bound copy');
    const boundCopy = calls.filter(c => c.action === 'storage-copy').at(-1);
    check(boundCopy.source.connection === 'bob' && boundCopy.source.source === peer.id
        && boundCopy.destination.source === 'local', 'Paste lost the pairing binding');
    await tick();
    publishBeforeCopyReply = null;
    storageView.setStatusStream(false);
    await waitFor(() => jobRow('docs', '传输中')?.textContent.includes('正在写入目标设备，3 B，共 8 B'),
        'Materializing an archive lost its stage when file byte counts arrived');
    await waitFor(() => row(panes()[0], 'sample.txt') && !byId('pasteBtn').disabled,
        'The accepted job kept the refreshed destination locked');
    row(panes()[0], 'sample.txt').click();
    check(!byId('pasteBtn').disabled && !byId('crossCopy').disabled,
        'One running transfer blocked a second submission from the same panel');
    // 有别的复制在进行时被拒绝，原因要说清楚，并留在队列里等它结束，不反复提交。
    rejectCopy = '云盘 drive 已有复制任务正在进行，请等待其完成。';
    const beforeReject = calls.filter(c => c.action === 'storage-copy').length;
    byId('crossCopy').click();
    await waitFor(() => toasts().includes(rejectCopy) && jobRow('sample.txt', '排队中')?.textContent.includes(rejectCopy), 'The backend conflict message was lost');
    storageView.receiveStatus({jobs: [{...docsJob, bytes: 4}]});
    await tick(20);
    check(calls.filter(c => c.action === 'storage-copy').length === beforeReject + 1, 'A refused copy was submitted again while the blocker was still running');
    textButton(jobRow('sample.txt', '排队中'), '取消排队').click();
    rejectCopy = '';
    const beforeSecond = polls.length;
    byId('crossCopy').click();
    await waitFor(() => polls.length > beforeSecond, 'The second concurrent copy was not accepted');
    const fileJob = {id: 'new3', phase: 'running', name: 'sample.txt', target: '/sample.txt', bytes: 9, total: 10, speed: 2048};
    polls.at(-1)({jobs: [fileJob, docsJob]});
    await waitFor(() => running() === 2, 'Two running jobs were not shown');
    check(jobRow('sample.txt').textContent.includes('2 KiB/s'), 'Transfer speed missing');
    const fullCount = calls.filter(c => c.action === 'storage-copy').length;
    document.body.dispatchEvent(new KeyboardEvent('keydown', {key: 'v', ctrlKey: true, bubbles: true}));
    await tick();
    check(calls.filter(c => c.action === 'storage-copy').length === fullCount && jobRow('docs', '排队中') &&
        document.getElementById('activity-count').textContent === '1', 'Keyboard paste submitted a third copy instead of queueing it');
    textButton(jobRow('docs', '排队中'), '取消排队').click();
    const percent = name => jobRow(name, '传输中').querySelector('[role=progressbar]').getAttribute('aria-valuenow');
    check(percent('sample.txt') === '90' && percent('docs') === '37',
        'The two jobs did not display their own progress');
    storageView.receiveStatus({jobs: [{...fileJob, mode: 'segmented', bytes: 10, assisted_bytes: 4, stage: 'segments'}, docsJob]});
    check(jobRow('sample.txt').textContent.includes('其他设备协助接收 4 B') && !jobRow('docs').textContent.includes('协助'),
        'Assisted bytes must only appear on the corresponding transfer');
    check(jobRow('sample.txt').textContent.includes('正在确认最后的分片'), 'A full pipe was shown as a finished file');
    storageView.receiveStatus({jobs: [{...fileJob, bytes: 10, speed: null, stage: 'verify'}, docsJob]});
    check(jobRow('sample.txt').textContent.includes('正在校验') && !jobRow('sample.txt').textContent.includes('B/s'),
        'Local verification kept displaying the last download rate');
    storageView.receiveStatus({jobs: [fileJob, docsJob]});
    const stableJob = jobRow('sample.txt'), stableCancel = textButton(stableJob, '停止');
    const stableClipboard = byId('clipboard').querySelector('button');
    await waitFor(() => getComputedStyle(stableCancel).visibility === 'visible', 'Transfer action is still hidden');
    stableCancel.focus();
    check(document.activeElement === stableCancel, 'Transfer action could not receive focus before progress updates');
    let progressElements = 0;
    const createElement = document.createElement, createElementNS = document.createElementNS;
    document.createElement = function(...args) { progressElements++; return createElement.apply(this, args); };
    document.createElementNS = function(...args) { progressElements++; return createElementNS.apply(this, args); };
    try {
        for (let i = 0; i < 30; i++) storageView.receiveStatus({jobs: [{...fileJob, bytes: i % 10}, docsJob]});
    } finally { document.createElement = createElement; document.createElementNS = createElementNS; }
    check(progressElements === 0 && jobRow('sample.txt') === stableJob && document.activeElement === stableCancel &&
        byId('clipboard').querySelector('button') === stableClipboard,
        'Thirty progress frames replaced interactive controls or allocated ' + progressElements + ' DOM elements');
    storageView.receiveStatus({jobs: [{...fileJob, bytes: 0, total: 0, speed: null, lifecycle: 'preparing', preparing: '检查来源和目标'}, docsJob]});
    check(stableJob.textContent.includes('准备中') && stableJob.textContent.includes('正在检查来源和目标') && !stableCancel.hidden,
        'A copy that has not started was shown as transferring');
    storageView.receiveStatus({jobs: [{...fileJob, lifecycle: 'recovering'}, docsJob]});
    check(stableJob.textContent.includes('正在核对写入有没有结束') && !stableCancel.hidden && !stableCancel.disabled,
        'Recovering transfer lost its state or cancellation action');
    storageView.receiveStatus({jobs: [{...fileJob, lifecycle: 'unknown', lifecycle_error: '无法核实远端进程'}, docsJob]});
    check(stableJob.textContent.includes('无法核实远端进程') && !stableJob.textContent.includes('B/s') && !stableCancel.hidden,
        'Unknown transfer hid its uncertainty behind stale progress');
    storageView.receiveStatus({jobs: [fileJob, docsJob]});
    textButton(jobRow('sample.txt'), '文件明细').click();
    textButton(jobRow('docs'), '文件明细').click();
    await waitFor(() => detailReplies.length === 2, 'Missing job detail requests');
    check(calls.filter(c => c.action === 'storage-results').map(c => c.job).join() === 'new3,new2',
        'A detail request used the other running job');
    detailReplies[1]({entries: [{name: 'docs/child', message: '已复制'}]});
    detailReplies[0]({entries: [{name: 'sample.txt', message: '旧结果'}]});
    await waitFor(() => jobRow('docs').textContent.includes('docs/child'), 'Missing result details for the selected job');
    check(!side.textContent.includes('旧结果'), 'Late details replaced the current job');
    textButton(jobRow('docs'), '收起').click();
    panes()[0].querySelector('.fx-path button[aria-label="输入路径"]').click();
    const address = panes()[0].querySelector('.fx-path input');
    address.value = '/work/docs/current';
    address.dispatchEvent(new KeyboardEvent('keydown', {key: 'Enter', bubbles: true}));
    await waitFor(() => row(panes()[0], 'sample.txt')?.dataset.path === '/work/docs/current/sample.txt',
        'Could not open a nested destination while copying');
    const beforeFinish = browseCalls().length;
    const beforeCancel = polls.length;
    textButton(jobRow('docs'), '停止').click();
    await waitFor(() => polls.length > beforeCancel, 'Cancellation did not poll the worker');
    check(calls.filter(c => c.action === 'storage-cancel').at(-1).job === 'new2'
        && !textButton(jobRow('sample.txt'), '停止').disabled, 'Cancellation affected the other job');
    polls.at(-1)({jobs: [fileJob, {...docsJob, phase: 'cancelled'}]});
    await waitFor(() => toasts().includes('已停止复制 docs'), 'Second copy did not settle');
    await waitFor(() => !byId('pasteBtn').disabled && running() === 1,
        'Completing one transfer did not release its slot');
    check(browseCalls().length === beforeFinish + 1 && browseCalls().at(-1).location.path === '/work/docs/current',
        'A partially written destination subtree retained its stale listing');
    textButton(jobRow('docs'), '文件明细').click();
    await waitFor(() => detailReplies.length === 3, 'Missing completed transfer details request');
    detailReplies[2]({entries: [{name: 'docs/child', message: '已复制'}]});
    await waitFor(() => jobRow('docs').textContent.includes('docs/child'), 'Missing completed transfer details');
    storageView.setStatusStream(true);
    const beforeLateFrame = polls.length;
    storageView.receiveStatus({jobs: [fileJob]});
    await waitFor(() => polls.length > beforeLateFrame, 'A missing HTTP-confirmed completion was not checked');
    check(jobRow('docs')?.textContent.includes('docs/child'), 'A late SSE frame closed completed transfer details');
    polls.at(-1)({jobs: [fileJob, {...docsJob, phase: 'cancelled'}]});
    await tick();
    const beforeReconnect = polls.length;
    storageView.receiveStatus({jobs: []});
    await waitFor(() => polls.length > beforeReconnect, 'Missing jobs after reconnection were not checked');
    check(jobRow('sample.txt', '传输中') && running() === 1,
        'A buffered snapshot hid the active transfer before the readback finished');
    polls.at(-1)({jobs: []});
    await waitFor(() => !jobRow('sample.txt') && !jobRow('docs') && !byId('pasteBtn').disabled,
        'Pruned transfer history blocked submissions after reconnection');
    storageView.setStatusStream(false);
    // Two independent workers may have the same opaque ID. Detail and
    // cancellation requests must retain their execution identity.
    const remoteOwner = {device: 'remote-executor', account: 'bob', member: 'member', incarnation: 'incarnation'};
    const sameLocal = {...fileJob, name: 'local-same-id', phase: 'complete', mode: 'segmented', assisted_bytes: 4};
    const sameRemote = {...fileJob, name: 'remote-same-id', owner: remoteOwner,
        owner_device: remoteOwner.device, owner_name: '执行节点'};
    storageView.receiveStatus({jobs: [sameLocal, sameRemote]});
    check(jobRow('local-same-id').textContent.includes('其他设备协助接收 4 B'), 'Lost the completed transfer contribution');
    check(jobRow('local-same-id') && jobRow('remote-same-id'), 'Identical IDs on two owners collapsed into one row');
    storageView.receiveStatus({jobs: [sameRemote, {...sameLocal, phase: 'running'}]});
    check(jobRow('local-same-id', '已完成') && jobRow('remote-same-id').textContent.includes('由 执行节点 执行') && textButton(jobRow('remote-same-id'), '停止'),
        'A delayed frame revived the local copy or hid a remote worker with the same ID');
    const detailBefore = detailReplies.length;
    textButton(jobRow('remote-same-id'), '文件明细').click();
    await waitFor(() => detailReplies.length > detailBefore, 'Remote detail request missing');
    const remoteDetail = calls.filter(c => c.action === 'storage-results').at(-1);
    check(remoteDetail.task_scope === 'remote' && remoteDetail.owner.incarnation === remoteOwner.incarnation,
        'Remote details lost task ownership');
    detailReplies.at(-1)({entries: []});
    await tick();
    const cancelBefore = polls.length;
    textButton(jobRow('remote-same-id'), '停止').click();
    await waitFor(() => polls.length > cancelBefore, 'Remote cancellation did not refresh state');
    const remoteCancel = calls.filter(c => c.action === 'storage-cancel').at(-1);
    check(remoteCancel.task_scope === 'remote' && remoteCancel.owner.device === remoteOwner.device,
        'Remote cancellation lost execution ownership');
    polls.at(-1)({jobs: []});
    await waitFor(() => !jobRow('remote-same-id'), 'Remote task history did not refresh');
    const change = {id:'lease:test', destination:{source:'local',path:'/work/docs'},
        target:'/work/docs/current',directory:true};
    const changeBefore = browseCalls().length;
    storageView.receiveStatus({jobs:[],directory_changes:[change]});
    await waitFor(() => browseCalls().length > changeBefore, 'Resource owner change did not invalidate its directory');
    await tick();
    const changed = browseCalls().length;
    storageView.receiveStatus({jobs:[],directory_changes:[change]});
    await tick();
    check(browseCalls().length === changed, 'Repeated resource event caused another refresh');
    peer = null;
    panelDevices = [source];
    await load();
    check(!nav('远端新名称') && byId('clipboard').hidden, 'Unpair did not invalidate the clipboard and rail');
    check(calls.filter(c => c.action === 'storage-sources').length === sourceCalls, 'Node updates reran Rclone source discovery');

    // 云盘的用量和限额在文件页里直接查看和修改。
    const dialog = document.getElementById('cloud-policy-dialog'), note = document.getElementById('cloud-policy-note'), details = document.getElementById('cloud-details');
    WeviarUI.side.close();
    const cloudPane = () => panes()[1];
    cloudPane().querySelector('.fx-list').focus();
    byId('limits').click();
    check(dialog.open && note.textContent.includes('剩 0 B'), 'The dialog did not preserve zero and unknown capacity');
    check(['今天', '本月', '近 7 天流量'].every(text => details.textContent.includes(text)), 'Cloud periods and history were not presented separately');
    const history = details.querySelector('.history-disclosure');
    history.open = true;
    history.querySelector('summary').focus();
    cloudData.remotes[0].usage.upload.speed = 1024;
    drawCloudDialog();
    check(details.querySelector('.history-disclosure').open && document.activeElement.matches('.history-disclosure summary'),
        'A live quota update closed or unfocused the daily history');
    check(document.getElementById('cloud-reset-zone').value === 'UTC+05:45', 'Editor lost the existing fractional UTC offset');
    const save = () => textButton(dialog, '保存限额');
    dialog.querySelector('[name="upload_day_limit"]').value = '2';
    dialog.querySelector('[name="upload_limit"]').value = '5';
    dialog.querySelector('[name="download_rate"]').value = '1.5';
    document.getElementById('cloud-reset-zone').value = 'UTC-03:30';
    document.getElementById('cloud-reset-time').value = '08:30';
    save().click();
    await waitFor(() => !dialog.open && cloudPolicy.upload_day_limit === 2 * 2 ** 30, 'Cloud policy did not save');
    check(cloudPolicy.upload_limit === 5 * 2 ** 30 && cloudPolicy.download_rate === 1.5 * 2 ** 20 &&
        cloudPolicy.upload_rate === null && cloudPolicy.zone === 'UTC-03:30' && cloudPolicy.reset === '08:30',
        'Cloud policy periods, units or unlimited values are wrong');
    await waitFor(() => !save().disabled, 'First policy save did not finish');
    byId('limits').click();
    holdPolicy = true;
    save().click();
    await waitFor(() => releasePolicy, 'Policy save did not start');
    document.getElementById('cloud-policy-cancel').click();
    editCloudPolicy('warm');
    check(!save().disabled, 'An older policy request disabled a newly opened editor');
    holdPolicy = false;
    releasePolicy();
    await tick();
    check(dialog.open && document.getElementById('cloud-policy-title').textContent.startsWith('warm'),
        'A previous cloud policy response closed a different editor');
    document.getElementById('cloud-policy-cancel').click();
    cloudQuota = {total: 5 * 2 ** 30, used: 2 ** 30, free: 4 * 2 ** 30, free_estimated: true};
    await refreshCloud(true);
    byId('limits').click();
    await waitFor(() => note.textContent.includes('约剩 4 GiB'), 'The dialog did not label estimated free space');
    rejectCapacity = '云盘容量探测超时';
    await refreshCloud(true);
    await waitFor(() => note.textContent.includes(rejectCapacity), 'A failed capacity refresh hid its error behind old quota data');
    check(note.textContent.includes('约剩 4 GiB') && foot(cloudPane()).includes('约剩 4 GiB，共 5 GiB（上次读到）'),
        'A failed capacity refresh discarded or presented the old quota as fresh');
    rejectCapacity = '';
    await refreshCloud(true);
    await waitFor(() => !note.textContent.includes('云盘容量探测超时'), 'A successful capacity retry retained its old error');
    document.getElementById('cloud-policy-cancel').click();
    check(byId('rail').textContent.includes('约剩 4 GiB') && foot(cloudPane()).includes('约剩 4 GiB，共 5 GiB') && !foot(cloudPane()).includes('上次读到'),
        'The locations or the open cloud folder did not label estimated free space');

    available = false;
    byId('refresh').click();
    await waitFor(() => !byId('alert').hidden && byId('error').textContent === '当前设备未提供存储功能', 'Missing unavailable status');
    check(!byId('panes').querySelector('[role="option"]') && byId('copyBtn').disabled && byId('pasteBtn').disabled
        && byId('crossCopy').disabled, 'Unavailable storage kept stale entries or enabled copying');
    byId('splitBtn').click();
    check(panes().length === 1 && byId('crossCopy').hidden, 'Single-pane mode did not close the destination pane');

    managementPeers = ['update-peer', 'current-peer'].map(endpoint => ({endpoint, name: endpoint,
        result: {ssh_connected: true, node: {name: endpoint, version: installed.get(endpoint),
            capabilities: ['node.management.v1']}}}));
    panelDevices = [source, ...managementPeers.map(p => ({id: 'peer/' + p.endpoint, name: p.name,
        kind: 'peer', path: '/', status: 'online', connection: p.endpoint}))];
    await load();
    visit('devices');
    document.getElementById('manage-batch').click();
    const batch = document.getElementById('management-body');
    const installLabel = '更新选中的设备';
    await waitFor(() => batch.textContent.includes('还没有检查更新'), 'Opening batch management did not read status');
    textButton(batch, '全选').click();
    check(textButton(batch, installLabel).disabled, 'Install was offered before checking the release');
    textButton(batch, '检查更新').click();
    await waitFor(() => !textButton(batch, installLabel).disabled, 'Shared release did not identify eligible nodes');
    check(calls.filter(c => c.action === 'update-catalog').length === 1, 'Batch check fetched release metadata more than once');
    const current = [...batch.querySelectorAll('tr')].find(row => row.textContent.includes('current-peer'));
    check(current.children[3].textContent === '已是最新版本' && current.children[4].textContent === '', 'Current node displayed an update');
    const schedule = window.setTimeout;
    window.setTimeout = (fn, ms, ...args) => schedule(fn, ms === 2000 ? 10 : ms, ...args);
    textButton(batch, installLabel).click();
    check(document.getElementById('confirm-dialog').open && updateTrace.length === 0,
        'Install did not wait for the confirmation dialog');
    document.getElementById('confirm-accept').click();
    await waitFor(() => updateTrace.length === 4, 'Batch did not observe the installation results');
    check(updateTrace.join(',') === 'install update-peer,complete update-peer,install local,complete local',
        'The dashboard restarted its controller before confirming remote installation');

    // Keep the previous legacy branch coverage and exercise the new default
    // on a mesh where the target can accept staged packages.
    await waitFor(()=>!document.getElementById('management-refresh').disabled,'Legacy batch did not finish');
    document.getElementById('management-close').click();
    installed.set('update-peer','0.8.14');
    localCapabilities=['node.management.v1','node.update-provider.v1','node.update-staged.v1'];
    const candidate=managementPeers.find(p=>p.endpoint==='update-peer');
    candidate.result.node.version='0.8.14';
    candidate.result.node.capabilities.push('node.update-staged.v1');
    updateTrace.length=0;
    await load();
    document.getElementById('manage-batch').click();
    await waitFor(()=>!document.getElementById('management-refresh').disabled,'New batch status was not loaded');
    check(batch.querySelector('[aria-label="安装包来源"]').value==='local','Member download was not selected by default');
    batch.querySelector('[aria-label="选择 update-peer"]').click();
    textButton(batch,'检查更新').click();
    await waitFor(()=>!textButton(batch,installLabel).disabled,'Staged-capable target has no available update');
    check(!batch.textContent.includes('由它自己下载'),'Staged update method was not displayed');
    textButton(batch,installLabel).click();
    document.getElementById('confirm-accept').click();
    await waitFor(()=>updateTrace.length===2,'Member update did not reach the provider terminal receipt');
    check(updateTrace.join(',')==='distribute update-peer,delivered update-peer',
        'Member update attempted target-side GitHub downloading');

    await waitFor(()=>!document.getElementById('management-refresh').disabled,'Stable batch did not finish');
    document.getElementById('management-close').click();
    localCapabilities.push('node.update-alpha.v1');
    candidate.result.node.capabilities.push('node.update-alpha.v1');
    await load();
    document.getElementById('manage-batch').click();
    await waitFor(()=>!document.getElementById('management-refresh').disabled,'Alpha batch status was not loaded');
    const alpha='0.8.16-alpha.2';
    textButton(batch,'全选').click();
    batch.querySelector('[aria-label="选择 本机"]').click();
    batch.querySelector('[aria-label="实验版的版本号"]').value=alpha;
    textButton(batch,'检查实验版').click();
    const alphaButton='安装实验版 '+alpha;
    await waitFor(()=>[...batch.querySelectorAll('button')].some(b=>b.textContent===alphaButton&&!b.disabled),
        'Explicit alpha lookup did not identify the compatible target');
    check(calls.filter(c=>c.action==='update-catalog').at(-1).version===alpha,'Alpha lookup lost its exact version');
    check(batch.textContent.includes('要先更新到支持实验版的版本'),'Legacy nodes appeared eligible for alpha');
    textButton(batch,alphaButton).click();
    document.getElementById('confirm-accept').click();
    await waitFor(()=>installed.get('update-peer')===alpha,'Alpha never reached the chosen member');
    check(installed.get('current-peer')==='0.8.15','The alpha was distributed to an incompatible node');
    await waitFor(()=>!document.getElementById('management-refresh').disabled,'Alpha batch did not finish');
    window.setTimeout = schedule;
}


async function exerciseNativeExplorer() {
    const byId = id => document.getElementById('storage-' + id);
    const check = (condition, message) => { if (!condition) throw new Error(message); };
    const tick = () => new Promise(resolve => setTimeout(resolve, 10));
    async function waitFor(condition, message) {
        for (let i = 0; i < 150; i++) { if (condition()) return; await tick(); }
        throw new Error(message);
    }
    const local = {id:'local',kind:'local',name:'本机',path:'/work',status:'online'};
    const phone = {id:'peer/phone',kind:'native',platform:'android',name:'测试手机',path:'',connection:'generation-1',status:'online',object_storage:true};
    const owner = {endpoint:'e'.repeat(64),member:'m'.repeat(64),incarnation:'a'.repeat(32)};
    const object = id => ({owner,root:'grant',grant_version:7,object_id:id,version:null});
    const root = object('root'), sub = object('sub'), file = object('file');
    let finishSources;
    const calls = [];
    function objectEntry(name, reference, directory) {
        return {name,object:reference,location:{source:phone.id,connection:phone.connection,object:reference},directory,size:directory?null:5};
    }
    window.fetch = async (url, options) => {
        check(url === '/api/nodes', 'Unexpected API URL');
        let data;
        if (!options.body) data = {local:{name:'本机',platform:'linux',capabilities:['storage.explicit-dispatch.v1']},csrf:'fixture',peers:[{endpoint:'phone',last_resources:{disks:[{path:'/data',name:'内部数据分区',total:100,available:80}]}}],directory:[],storage_devices:[local,phone]};
        else {
            const p = JSON.parse(options.body); calls.push(p);
            if (p.action === 'storage-sources') {
                check(p.include_member_clouds===false,'First browse waited for member clouds');
                await new Promise(resolve=>{finishSources=resolve;});
                data = {sources:[local,phone,{id:"remote/slow",name:"云盘",kind:"remote",path:"",status:"configured"}],available:true};
            }
            else if (p.action === 'storage-cloud-summary') data = {remotes:[],capacities:{}};
            else if (p.action === 'storage-status') data = {jobs:[]};
            else if (p.action === 'storage-copy') data = {job:'native-copy'};
            else if (p.action === 'storage-browse') {
                const location=p.location;
                if (location.source === phone.id) {
                    check(location.connection === phone.connection, 'Native generation was lost');
                    check(!location.object || !Object.hasOwn(location,'path'), 'Object navigation invented a filesystem path');
                    const entries=!location.object ? [objectEntry('已授权目录',root,true)] :
                        location.object.object_id==='root' ? [objectEntry('子目录',sub,true),objectEntry('hello.txt',file,false)] :
                        [objectEntry('inside.txt',object('inside'),false)];
                    data={object_storage:true,path:null,connection:phone.connection,location,entries,total:entries.length,matched:entries.length,next:null};
                } else data={path:location.path,parent:'/',breadcrumbs:[],entries:[],total:0,matched:0,next:null};
            } else throw new Error('Unexpected operation: '+p.action);
        }
        return new Response(JSON.stringify(data));
    };
    await new Promise(resolve => document.addEventListener('DOMContentLoaded',resolve,{once:true}));
    await waitFor(() => !document.getElementById('home-view').hidden,'No node snapshot');
    document.querySelector('#main-nav [data-key=storage]').click();
    const pane=()=>byId('panes').querySelector('.fx-pane');
    const row=name=>[...pane().querySelectorAll('[role="option"]')].find(e=>e.querySelector('.fx-name').textContent===name);
    const nav=name=>[...byId('rail').querySelectorAll('.fx-loc')].find(b=>b.querySelector('.grow').textContent===name);
    const refreshing=()=>!pane().querySelector('.fx-foot .fx-late').hidden;
    await waitFor(()=>nav('测试手机'),'Native source is missing');
    check(!byId('rail').textContent.includes('/data'), 'Android capacity leaked into folder navigation');
    storageView.openLocation('remote/slow','');
    storageView.openLocation(phone.id, '/data', phone.connection);
    await waitFor(()=>row('已授权目录'),'Disk shortcut must open the authorized root catalog');
    check(calls.some(p=>p.action==='storage-browse' && p.location.source==='local'),'Home must load while the catalog is pending');
    finishSources();await tick();
    check(row('已授权目录'),'Late catalog reset the active member folder');
    check(!pane().querySelector('.note').hidden && pane().querySelector('.note').textContent.includes('开放手机文件夹'),'Missing phone authorization guidance');
    check(!calls.some(p => p.location?.path === '/data'), 'Sent a filesystem path to Android');
    nav('测试手机').click();
    await waitFor(()=>row('已授权目录'),'Native root catalog did not load');
    row('已授权目录').dispatchEvent(new MouseEvent('dblclick',{bubbles:true}));
    await waitFor(()=>row('hello.txt'),'SAF root did not load');
    check(pane().querySelector('.note').hidden,'Authorization hint leaked into a folder');
    row('子目录').dispatchEvent(new MouseEvent('dblclick',{bubbles:true}));
    await waitFor(()=>row('inside.txt'),'Child ObjectRef did not load');
    pane().querySelector('[aria-label="上一级"]').click();
    await waitFor(()=>row('hello.txt'),'Object parent navigation failed');
    pane().querySelector('[aria-label="上一级"]').click();
    await waitFor(()=>row('已授权目录'),'Native catalog parent navigation failed');
    row('已授权目录').dispatchEvent(new MouseEvent('dblclick',{bubbles:true}));
    await waitFor(()=>row('hello.txt') && !refreshing(),'Root re-read did not finish');
    row('hello.txt').click();
    byId('copyBtn').click();
    check(!byId('rail').textContent.includes('/data'), 'Android capacity leaked into folder navigation');
    storageView.openLocation(phone.id, '/data', phone.connection);
    await waitFor(()=>row('已授权目录'),'Disk shortcut must open the authorized root catalog');
    check(calls.some(p=>p.action==='storage-browse' && p.location.source==='local'),'Home must load while the catalog is pending');
    finishSources();await tick();
    check(row('已授权目录'),'Late catalog reset the active member folder');
    check(!pane().querySelector('.note').hidden && pane().querySelector('.note').textContent.includes('开放手机文件夹'),'Missing phone authorization guidance');
    check(!calls.some(p => p.location?.path === '/data'), 'Sent a filesystem path to Android');
    nav('测试手机').click();
    await waitFor(()=>row('已授权目录') && !refreshing(),'Native catalog did not reopen');
    check(byId('pasteBtn').disabled,'The grant catalog must not be offered as a writable directory');
    pane().dispatchEvent(new KeyboardEvent('keydown',{key:'v',ctrlKey:true,bubbles:true}));
    await tick();
    check(!calls.some(c=>c.action==='storage-copy'),'Keyboard paste submitted a copy without a destination ObjectRef');
    nav('本机').click();
    await waitFor(()=>!byId('pasteBtn').disabled,'Native clipboard cannot target a local directory');
    const executorMenu = new MouseEvent('contextmenu',{bubbles:true,cancelable:true});
    byId('pasteBtn').dispatchEvent(executorMenu);
    check(!executorMenu.defaultPrevented,'Native transfers must not offer unsupported remote executors');
    byId('pasteBtn').click();
    await waitFor(()=>calls.some(c=>c.action==='storage-copy'),'Native copy was not submitted');
    const copy=calls.find(c=>c.action==='storage-copy');
    check(JSON.stringify(copy.source.object)===JSON.stringify(file),'Copy lost owner, grant version, or opaque object');
    check(copy.source.connection===phone.connection && !Object.hasOwn(copy.source,'path'),'Copy lost native connection or fabricated a path');
    check(copy.destination.source==='local' && copy.destination.path==='/work','Copy changed the selected destination');
}

// 多选以后逐项提交：同一个云盘一次只交一项，被拒绝的留下原因，结果不明的不重发。
async function exerciseSelection() {
    const byId = id => document.getElementById('storage-' + id);
    const check = (condition, message) => { if (!condition) throw new Error(message); };
    const tick = (ms = 10) => new Promise(resolve => setTimeout(resolve, ms));
    async function waitFor(condition, message) {
        for (let i = 0; i < 150; i++) { if (condition()) return; await tick(); }
        throw new Error(message);
    }
    const local = {id: 'local', kind: 'local', name: '本机', path: '/work', status: 'online', roots: ['/'], shortcuts: []};
    const drive = {id: 'remote/drive', kind: 'remote', name: '云盘', path: '', status: 'configured'};
    let names = ['a.txt', 'b.txt', 'c.txt', 'd.txt'], refuse = '', offline = false;
    const copies = [], jobs = [];
    let releaseSubmit;
    // The file list shows browser-local time, even when the API sends a UTC timestamp.
    const modified = new Date(2026, 11, 22, 23, 48, 1, 500).toISOString();
    const file = (folder, name, i) => ({name, path: folder + '/' + name, directory: false, size: (i + 1) * 1024, type: 'txt', modified});
    window.fetch = async (url, options) => {
        let data;
        if (!options.body) data = {local: {name: '本机', platform: 'linux', capabilities: []}, csrf: 'fixture', peers: [], directory: [], storage_devices: [local]};
        else {
            const p = JSON.parse(options.body);
            if (p.action === 'storage-sources') data = {sources: [local, drive], available: true};
            else if (p.action === 'storage-cloud-summary') data = {remotes: [], capacities: {}};
            else if (p.action === 'storage-status') data = {jobs: jobs.map(job => ({...job}))};
            else if (p.action === 'storage-browse') {
                const {source, path} = p.location, work = source === 'local' && path === '/work';
                const entries = work ? [{name: 'docs', path: '/work/docs', directory: true}, ...names.map((name, i) => file('/work', name, i))] : [];
                data = {path, parent: path === '/work/docs' ? '/work' : path, breadcrumbs: [{name: path || '云盘', path}], entries, total: entries.length, matched: entries.length, next: null};
            } else if (p.action === 'storage-copy') {
                copies.push(p);
                if (copies.length === 4) await new Promise(resolve => { releaseSubmit = resolve; });
                if (offline) throw new TypeError('Failed to fetch');
                check(!jobs.some(job => job.phase === 'running' && job.destination.source === p.destination.source), 'Two copies were sent to one cloud at the same time');
                if (refuse && p.source.path.endsWith(refuse)) return new Response(JSON.stringify({error: '没有权限读取 ' + refuse}), {status: 400});
                const name = p.source.path.split('/').at(-1);
                jobs.unshift({id: 'job' + copies.length, name, phase: 'running', directory: p.directory, source: p.source, destination: p.destination, bytes: 0, total: 10});
                data = {job: jobs[0].id};
            } else throw new Error('Unexpected operation: ' + p.action);
        }
        return new Response(JSON.stringify(data));
    };
    await new Promise(resolve => document.addEventListener('DOMContentLoaded', resolve, {once: true}));
    await waitFor(() => !document.getElementById('home-view').hidden, 'No node snapshot');
    document.querySelector('#main-nav [data-key=storage]').click();
    const panes = () => [...byId('panes').querySelectorAll('.fx-pane')], list = () => panes()[0].querySelector('.fx-list');
    const rows = (pane = panes()[0]) => [...pane.querySelectorAll('[role="option"]')], nameOf = row => row.querySelector('.fx-name').textContent;
    const row = name => rows().find(item => nameOf(item) === name), chosen = () => rows().filter(item => item.getAttribute('aria-selected') === 'true').map(nameOf).join();
    const click = (name, keys = {}) => row(name).dispatchEvent(new MouseEvent('click', {bubbles: true, ...keys}));
    const press = (key, keys = {}) => list().dispatchEvent(new KeyboardEvent('keydown', {key, bubbles: true, cancelable: true, ...keys}));
    const side = document.getElementById('side'), toasts = () => document.getElementById('toast-stack').textContent;
    const job = (name, state) => [...side.querySelectorAll('.job')].find(item => item.querySelector('b').textContent === '复制 ' + name && item.querySelector('.state').textContent === state);
    const button = (root, text) => [...root.querySelectorAll('button')].find(item => item.textContent === text && !item.hidden);
    const settle = async (phase = 'complete') => { jobs.find(item => item.phase === 'running').phase = phase; storageView.receiveStatus({jobs: jobs.map(item => ({...item}))}); await tick(); };
    await waitFor(() => row('a.txt'), 'Files did not load');
    check(rows()[0].textContent.includes('文件夹') && row('a.txt').textContent.includes('2026/12/22 23:48') && row('a.txt').textContent.includes('TXT 文档1 KiB'), 'Columns lost the date, type or size');

    const kept = row('b.txt');
    click('a.txt');
    click('c.txt', {shiftKey: true});
    check(chosen() === 'a.txt,b.txt,c.txt' && panes()[0].querySelector('.fx-foot').textContent.includes('已选 3 项，6 KiB'), 'Shift did not select the range');
    click('b.txt', {ctrlKey: true});
    check(chosen() === 'a.txt,c.txt' && row('b.txt') === kept, 'Ctrl did not toggle one row in place');
    press('a', {ctrlKey: true});
    check(chosen() === 'docs,a.txt,b.txt,c.txt,d.txt', 'Ctrl+A did not select the page');
    press('Escape');
    check(!chosen() && byId('copyBtn').disabled, 'Escape kept the selection');
    press('c');
    press('ArrowDown', {shiftKey: true});
    check(chosen() === 'c.txt,d.txt', 'Typing a name or Shift+Arrow selected the wrong rows');
    names = ['0-new.txt', ...names];
    press('F5');
    await waitFor(() => row('0-new.txt'), 'Refresh did not load the new file');
    check(chosen() === 'c.txt,d.txt', 'A changed listing moved the selection to other files');

    const opened = location.hash;
    row('docs').dispatchEvent(new MouseEvent('dblclick', {bubbles: true}));
    await waitFor(() => location.hash.endsWith(encodeURIComponent('/work/docs')) && !rows().length, 'Opening a folder did not change the address');
    history.back();
    await waitFor(() => location.hash === opened && chosen() === 'docs', 'Going back lost the previous folder');

    byId('splitBtn').click();
    await waitFor(() => panes().length === 2 && panes()[1].querySelector('.fx-foot').textContent.startsWith('0 个项目'), 'The cloud pane did not load');
    refuse = 'b.txt';
    click('a.txt');
    click('c.txt', {shiftKey: true});
    byId('crossCopy').click();
    await waitFor(() => job('a.txt', '传输中') && job('b.txt', '排队中') && job('c.txt', '排队中'), 'The selected items were not queued');
    await settle();
    await waitFor(() => job('a.txt', '已完成') && job('c.txt', '传输中'), 'A refused item stopped the rest of the queue');
    check(job('b.txt', '失败').textContent.includes('没有权限读取 b.txt'), 'The refused item lost its reason');
    await settle();
    await waitFor(() => toasts().includes('2 项已复制到 云盘，另外 1 项没有完成'), 'The group did not report its result');
    refuse = '';
    button(job('b.txt', '失败'), '再试一次').click();
    await waitFor(() => releaseSubmit && job('b.txt', '提交中'), 'Submitted copy remained queued');
    check(!button(job('b.txt', '提交中'), '取消排队'), 'A submitted copy can still be dropped');
    releaseSubmit();
    await waitFor(() => job('b.txt', '传输中'), 'The refused item could not be retried');
    await settle();
    check(copies.map(copy => copy.source.path.at(-5)).join('') === 'abcb', 'Items were sent in the wrong order or more than once: ' + copies.length);

    const data = new DataTransfer(), fire = (type, node) => { const event = new DragEvent(type, {bubbles: true, cancelable: true, dataTransfer: data}); node.dispatchEvent(event); return event.defaultPrevented; };
    fire('dragstart', row('d.txt'));
    check(!fire('dragover', list()) && fire('dragover', row('docs')) && fire('dragover', panes()[1].querySelector('.fx-list')), 'Dragging offered the same folder or refused a valid one');
    fire('drop', panes()[1].querySelector('.fx-list'));
    await waitFor(() => copies.length === 5, 'Dropping did not start a copy');
    check(copies[4].source.path === '/work/d.txt' && copies[4].destination.source === drive.id && copies[4].destination.path === '', 'Dropping changed the source or destination');
    await settle();
    await waitFor(() => toasts().includes('d.txt 已复制到 云盘'), 'The dropped file did not finish');

    offline = true;
    click('a.txt');
    byId('crossCopy').click();
    await waitFor(() => toasts().includes('不确定「a.txt」有没有开始复制'), 'An unknown submission was not reported');
    offline = false;
    storageView.receiveStatus({jobs: jobs.map(item => ({...item}))});
    await tick(50);
    check(copies.length === 6 && !button(side, '再试一次'), 'An unknown submission was sent again');

    click('c.txt');
    click('d.txt', {shiftKey: true});
    byId('crossCopy').click();
    await waitFor(() => copies.length === 7 && job('c.txt', '传输中'), 'Second group did not start');
    jobs.shift();
    storageView.receiveStatus({jobs: jobs.map(item => ({...item})), dispatch_warning: '另一台设备的回执损坏'}, true);
    await waitFor(() => copies.length === 8 && job('d.txt', '传输中'), 'A remote receipt warning blocked local submissions');
    check(copies[7].source.path.endsWith('d.txt'), 'A missing job was submitted twice');
    await settle();
}

function browserCheckExplorer(t, narrow = false, exercise = exerciseExplorer) {
    const browsers = process.env.CHROME_BIN ? [process.env.CHROME_BIN] : ['google-chrome', 'chromium', 'chromium-browser'];
    const chrome = browsers.find(bin => process.platform === 'win32' && path.isAbsolute(bin)
        ? fs.existsSync(bin) : spawnSync(bin, ['--version'], {encoding: 'utf8'}).status === 0);
    assert.ok(chrome, 'Set CHROME_BIN to a Chrome or Chromium executable to run the storage UI regression.');
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'wevia-storage-ui-'));
    t.after(() => fs.rmSync(dir, {recursive: true, force: true}));
    const root = path.resolve(__dirname, '..');
    const html = fs.readFileSync(path.join(root, 'nodes.html'), 'utf8').replace(/(href|src)="\/([^"/]+)"/g,
        (_, attr, file) => `${attr}="${pathToFileURL(path.join(root, file)).href}"`);
    const harness = `<script>function report(message) { document.body.textContent = message; if (parent !== window) parent.postMessage(message, '*'); }
        (${exercise.toString()})().then(() => report('EXPLORER_PASS'), error => report('EXPLORER_FAIL ' + error.stack));</script>`;
    let page = path.join(dir, 'index.html');
    fs.writeFileSync(page, html.replace('<head>', '<head>' + harness));
    if (narrow) {
        const child = pathToFileURL(page).href;
        page = path.join(dir, 'viewport.html');
        fs.writeFileSync(page, '<!doctype html><body><iframe id="viewport" width="360" height="860" style="border:0" src="' + child + '"></iframe>' +
            '<script>addEventListener("message", e => { if (e.source === document.getElementById("viewport").contentWindow) document.body.textContent = e.data; });</script></body>');
    }
    const {stdout, stderr, status, error} = spawnSync(chrome, ['--headless', '--no-sandbox', '--disable-gpu', '--force-prefers-reduced-motion',
        '--disable-dev-shm-usage', '--window-size=1440,960', `--user-data-dir=${path.join(dir, 'profile')}`, '--virtual-time-budget=8000',
        '--dump-dom', pathToFileURL(page).href], {encoding: 'utf8', timeout: 30000});
    assert.ifError(error);
    assert.equal(status, 0, stderr);
    assert.match(stdout.slice(stdout.lastIndexOf('<body>')), /<body>EXPLORER_PASS<\/body>/);
}
test('the storage explorer uses the node API and ignores stale browse and transfer responses', t => browserCheckExplorer(t));
test('the storage panes, cloud policies and transfer controls fit a 360px viewport', t => browserCheckExplorer(t, true));

test('native storage retains ObjectRef navigation, parent history and copy destinations', t => browserCheckExplorer(t, false, exerciseNativeExplorer));
test('selected files are copied one at a time per cloud, and refused or uncertain ones are not repeated', t => browserCheckExplorer(t, false, exerciseSelection));

test('phone transfer controls follow the local attempt and Shift tracks refreshed entries', () => {
    const code = fs.readFileSync(path.join(__dirname, '..', 'storage.js'), 'utf8');
    const view = require('node:vm').runInNewContext(code.replace('sync: syncDevices,',
        'jobKey, jobRequest, latestAttempt, restoreSelection, choose, picked, pickKeys,')
        .replace('focusPane(pane);\n        if (range)', 'if (range)')
        .replace('mark(pane, index);\n        toolbar();', 'pane.mark = index;') + '\nstorageView',
        {WeviarUI: {}, ResizeObserver: class {}});
    const old = {id:'copy', mode:'native', phase:'cancelled', owner_device:'this', attempt:1};
    const next = {...old, task_scope:'local', phase:'running', attempt:2};
    const remote = {...next, task_scope:'remote', owner_device:'other', owner:{device:'other'}};
    assert.equal(view.jobKey({job:'copy'}), view.jobKey(next));
    assert.equal(view.jobRequest(old).task_scope, 'local');
    assert.equal(view.jobRequest(next).task_scope, 'local');
    assert.equal(view.jobRequest(next).attempt, 2);
    assert.equal(view.jobRequest({...old, attempt:undefined}).attempt, 0);
    assert.equal(view.jobRequest(remote).attempt, undefined);
    assert.equal(view.jobRequest({id:'plain', attempt:3}).attempt, undefined);
    assert.notEqual(view.jobKey(remote), view.jobKey(next));
    assert.equal(view.jobRequest(remote).task_scope, 'remote');
    assert.equal(view.latestAttempt(old, next), next);
    assert.equal(view.latestAttempt(next, old), next);
    const completed = {...next, phase:'complete'};
    assert.equal(view.latestAttempt(completed, next), completed);
    const discarded = {...old, checkpoint_discarded:true};
    assert.equal(view.latestAttempt(discarded, old), discarded);
    assert.equal(view.latestAttempt({...remote,phase:'unknown'}, remote),remote);
    const pane = {mark:199, anchor:199, selected:new Set([199])};
    const longer = {entries:Array.from({length:200}, (_,path)=>({path}))};
    const shorter = {entries:[{path:199}, {path:0}]};
    pane.result = longer;
    view.restoreSelection(pane, shorter, {result:longer, picks:view.pickKeys(pane)});
    assert.equal(pane.anchor,0);
    view.choose(pane,1,{range:true});
    assert.deepEqual(Array.from(view.picked(pane), x => x.path), [199,0]);
    view.restoreSelection(pane, {entries:[{path:9}]}, null);
    view.choose(pane,0,{range:true});
    assert.deepEqual(Array.from(view.picked(pane), x => x.path), [9]);
});

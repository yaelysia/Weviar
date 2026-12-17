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
    const tabs = document.getElementById('workspace-tabs');
    await waitFor(() => !document.getElementById('mesh-settings').disabled, 'No node snapshot');
    textButton(tabs, '存储').click();
    await waitFor(() => releaseOldBrowse && polls.length, 'Initial requests missing');
    textButton(byId('rail'), '工作目录').click();
    const panes = () => [...byId('panes').querySelectorAll('.pane')];
    const row = (pane, name) => [...pane.querySelectorAll('[role="option"]')].find(el => el.querySelector('.name').textContent === name);
    await waitFor(() => row(panes()[0], 'sample.txt'), 'New navigation waited for the obsolete directory');
    check(calls.filter(c => c.action === 'storage-browse').length === 2, 'Latest navigation did not overtake the old read');
    releaseOldBrowse();
    await tick();
    check(byId('rail').textContent.includes('3 KiB 可用') && panes()[0].querySelector('.current-volume').textContent.includes('3 KiB 可用'), 'Volume capacity missing from storage navigation or current directory');
    check(row(panes()[0], 'sample.txt').dataset.path === '/work/sample.txt', 'A stale browse replaced the current directory');
    const initialReads = calls.filter(c => c.action === 'storage-browse').length;
    byId('viewBtn').click();
    check(row(panes()[0], 'sample.txt').classList.contains('filecard'), 'Grid switch did not render cards');
    byId('viewBtn').click();
    check(panes()[0].querySelector('.table-head .col-modified') && calls.filter(c => c.action === 'storage-browse').length === initialReads,
        'Switching presentation refetched the directory or lost the modified column');
    holdReturn = true;
    byId('newTab').click();
    check(byId('tabs').children.length === 2 && row(panes()[0], 'sample.txt'),
        'Cached directory did not render synchronously before its request completed');
    check(panes()[0].querySelector('.panel-status').textContent.includes('正在刷新'), 'Cached page is not marked as refreshing');
    row(panes()[0], 'sample.txt').click();
    check(byId('copyBtn').disabled, 'A cached page allowed a copy before verification');
    await waitFor(() => releaseReturn, 'Background refresh did not start');
    holdReturn = false; releaseReturn();
    await waitFor(() => !byId('copyBtn').disabled, 'Identical readback lost the selection or failed to unlock copying');
    byId('tabs').querySelector('.active [aria-label="关闭标签页"]').click();
    check(byId('tabs').children.length === 1 && panes().length === 1, 'Closing a tab did not restore the original pane');

    byId('splitBtn').click();
    await waitFor(() => panes().length === 2 && row(panes()[1], 'sample.txt'), 'Second pane did not load');
    const [left, right] = panes();
    await waitFor(() => releaseCapacity && byId('rail').textContent.includes('8 KiB 可用'), 'Initial summary did not hydrate cached cloud capacities');
    check(right.querySelector('.current-volume').textContent.includes('上次采样') &&
        right.querySelector('.current-volume').textContent.includes('2 KiB 可用'), 'Expired capacity was cleared before its probe completed');
    check(!calls.some(c => c.action === 'storage-cloud-capacity' && c.remote === 'warm'), 'Fresh capacity triggered an individual probe');
    const browsesBeforeCapacity = calls.filter(c => c.action === 'storage-browse').length;
    await refreshCloud(true);
    check(calls.filter(c => c.action === 'storage-cloud-capacity' && c.remote === 'drive').length === 1,
        'An explicit refresh started a duplicate capacity probe');
    releaseCapacity();
    await waitFor(() => calls.filter(c => c.action === 'storage-cloud-capacity' && c.remote === 'drive').length === 2,
        'An explicit refresh during a pending capacity probe was discarded');
    await waitFor(() => byId('rail').textContent.includes('0 B 可用') &&
        right.querySelector('.current-volume').textContent.includes('0 B 可用'), 'Late capacity response did not update the cloud rail and open directory');
    check(calls.filter(c => c.action === 'storage-browse').length === browsesBeforeCapacity, 'Cloud capacity update rescanned the directory');
    check(byId('crossCopy').hidden, 'Cross-pane copy was offered before a selection');
    const metadataAction = textButton(right.querySelector('.current-volume'), '限额设置');
    const cloudLocation = byId('rail').querySelector('[data-source="remote/drive"]');
    metadataAction.focus();
    storageView.setCloudRows(cloudData.remotes.map(cloud => ({...cloud, usage: {...cloud.usage,
        upload: {...cloud.usage.upload, speed: 2048}}})));
    check(metadataAction.isConnected && cloudLocation.isConnected && document.activeElement === metadataAction,
        'An unrelated transfer speed update rebuilt the storage rail or quota shortcut');
    storageView.setCloudRows(cloudData.remotes);
    metadataAction.click();
    check(document.getElementById('cloud-policy-dialog').open, 'Pane quota shortcut did not target its cloud');
    document.getElementById('cloud-policy-cancel').click();
    const duplicates = right.querySelectorAll('[role="option"]');
    duplicates[1].click();
    check(right.querySelectorAll('[aria-selected="true"]').length === 1 && duplicates[1].classList.contains('selected'),
        'Selecting one duplicate name selected multiple rows');
    check(byId('copyBtn').disabled && byId('crossCopy').disabled && byId('toast').textContent.includes('同名'),
        'A duplicate object was offered for a path-based copy');
    const leftRect = left.getBoundingClientRect(), rightRect = right.getBoundingClientRect();
    const narrow = matchMedia('(max-width: 700px)').matches;
    check(leftRect.width > 0 && rightRect.width > 0 && (narrow
        ? rightRect.top >= leftRect.bottom - 1 && Math.abs(rightRect.left - leftRect.left) <= 1
        : rightRect.left >= leftRect.right - 1 && Math.abs(rightRect.top - leftRect.top) <= 1),
        'Split panes do not fit the current viewport');
    check(document.documentElement.scrollWidth <= innerWidth + 1 && left.querySelector('.filearea').clientHeight > 0,
        'Storage controls overflow the viewport or hide the file area');
    const search = left.querySelector('input[type="search"]');
    const browseCalls = () => calls.filter(c => c.action === 'storage-browse');
    left.querySelector('[aria-label="刷新目录"]').click();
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
    check(left.querySelector('.panel-status').textContent.includes('2 / 250'), 'Missing server counts');
    textButton(left, '下一页').click();
    await waitFor(() => row(left, 'needle2.txt'), 'Second page did not load');
    const page = calls.filter(c => c.action === 'storage-browse').at(-1);
    check(page.query === 'needle' && page.location.path === '/work' && page.sort === 'name' && page.order === 'asc'
        && !page.refresh && JSON.stringify(page.after) === JSON.stringify(cursor), 'Search or pagination contract was lost');
    check(row(right, 'sample.txt'), 'Left navigation changed the destination pane');

    row(left, 'needle2.txt').click();
    check(!byId('crossCopy').hidden && byId('crossCopy').textContent === '复制到右栏',
        'Source selection did not expose the directional action');
    byId('copyBtn').click();
    check(!byId('clipboard').hidden && !calls.some(c => c.action === 'storage-copy'), 'Selecting Copy should only fill the clipboard');
    byId('crossCopy').click();
    await waitFor(() => polls.length >= 2, 'New transfer was not polled');
    check(byId('transferDrawer').classList.contains('open'), 'The accepted copy did not open the transfer drawer');
    const drawerRect = byId('transferDrawer').getBoundingClientRect(), viewRect = byId('view').getBoundingClientRect();
    check(drawerRect.left >= viewRect.left && drawerRect.right <= viewRect.right && drawerRect.top >= viewRect.top,
        'Transfer controls extend outside the storage viewport');
    const copies = calls.filter(c => c.action === 'storage-copy');
    check(copies.length === 1 && copies[0].source.source === 'local' && copies[0].source.path === '/work/needle2.txt'
        && copies[0].source.object_id === 'object-2'
        && copies[0].destination.source === remote.id && copies[0].destination.path === '' && copies[0].directory === false,
    'Copy did not preserve the backend source and destination');
    polls[0]({jobs: []});
    await tick();
    check(byId('crossCopy').disabled && byId('toast').textContent.includes('已开始复制'), 'An old poll finished the new copy');
    storageView.setStatusStream(true);
    storageView.receiveStatus({jobs: []});
    check(byId('crossCopy').disabled, 'A buffered stream frame unlocked an unconfirmed copy');
    const missingRead = polls.at(-1);
    storageView.receiveStatus({jobs: []});
    check(polls.at(-1) === missingRead, 'Repeated buffered frames kept restarting the same readback');
    storageView.receiveStatus({jobs: [{id: 'other', phase: 'complete', name: 'other', target: '/a'},
        {id: 'new', phase: 'cancelled', name: 'needle2.txt', target: '/b'}]});
    missingRead({jobs: []});
    await waitFor(() => byId('toast').textContent.includes('已取消'), 'Missing terminal state for the selected job');
    storageView.receiveStatus({jobs: [{id: 'new', phase: 'running', name: 'needle2.txt'}]});
    check(!byId('transferFooter').textContent.includes('进行中'), 'A buffered frame revived a cancelled transfer');
    storageView.setStatusStream(false);

    // The existing node snapshot refresh updates the rail and revokes old
    // file references, without polling Rclone configuration on every probe.
    const nav = name => [...byId('rail').querySelectorAll('.navrow')]
        .find(item => item.querySelector('.nlabel').textContent === name);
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
    await waitFor(() => !panes()[0].querySelector('.panel-status').textContent.includes('正在刷新'), 'Peer refresh did not finish');
    check(calls.filter(c => c.action === 'storage-browse').at(-1).location.connection === 'alice', 'Peer browse was not bound');
    row(panes()[0], 'docs').click();
    byId('copyBtn').click();
    const beforeRename = calls.filter(c => c.action === 'storage-browse').length;
    peer = {...peer, name: '远端新名称', status: 'offline'};
    panelDevices = [source, peer];
    await load();
    check(nav('远端新名称').classList.contains('offline') && !byId('clipboard').hidden
        && row(panes()[0], 'docs').classList.contains('selected'), 'A metadata-only refresh lost the selection or status');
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
    await waitFor(() => row(panes()[0], 'sample.txt') && !panes()[0].querySelector('.panel-status').textContent.includes('正在刷新'), 'Return to local folder failed');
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
    await waitFor(() => byId('transferDrawer').textContent.includes('正在目标设备写入文件 · '),
        'Materializing an archive lost its stage when file byte counts arrived');
    await waitFor(() => row(panes()[0], 'sample.txt') && !byId('pasteBtn').disabled,
        'The accepted job kept the refreshed destination locked');
    row(panes()[0], 'sample.txt').click();
    check(!byId('pasteBtn').disabled && !byId('crossCopy').disabled,
        'One running transfer blocked a second submission from the same panel');
    rejectCopy = '云盘 drive 已有复制任务正在进行，请等待其完成。';
    byId('crossCopy').click();
    await waitFor(() => byId('toast').textContent === rejectCopy, 'The backend conflict message was lost');
    rejectCopy = '';
    const beforeSecond = polls.length;
    byId('crossCopy').click();
    await waitFor(() => polls.length > beforeSecond, 'The second concurrent copy was not accepted');
    const fileJob = {id: 'new3', phase: 'running', name: 'sample.txt', target: '/sample.txt', bytes: 9, total: 10, speed: 2048};
    polls.at(-1)({jobs: [fileJob, docsJob]});
    await waitFor(() => byId('transferFooter').textContent.includes('2 项进行中'), 'Two running jobs were not shown');
    check(byId('pasteBtn').disabled && byId('crossCopy').disabled, 'Two running transfers left copy controls enabled');
    check(byId('transferDrawer').textContent.includes('并行槽位 2 / 2') && byId('runningCount').textContent === '2'
        && byId('transferDrawer').textContent.includes('2 KB/s'), 'Transfer count, slot use or speed missing');
    const fullCount = calls.filter(c => c.action === 'storage-copy').length;
    document.body.dispatchEvent(new KeyboardEvent('keydown', {key: 'v', ctrlKey: true, bubbles: true}));
    check(calls.filter(c => c.action === 'storage-copy').length === fullCount, 'Keyboard paste submitted a third copy');
    const jobRow = name => [...byId('transferDrawer').querySelectorAll('.job')]
        .find(el => el.querySelector('.jobtop').textContent.includes(name));
    check(jobRow('sample.txt').textContent.includes('90%') && jobRow('docs').textContent.includes('37%'),
        'The two jobs did not display their own progress');
    storageView.receiveStatus({jobs: [{...fileJob, mode: 'segmented', bytes: 10, assisted_bytes: 4, stage: 'segments'}, docsJob]});
    check(jobRow('sample.txt').textContent.includes('成员协作接收 4') && !jobRow('docs').textContent.includes('成员协作'),
        'Assisted bytes must only appear on the corresponding transfer');
    check(jobRow('sample.txt').textContent.includes('正在确认最后的分片'), 'A full pipe was shown as a finished file');
    storageView.receiveStatus({jobs: [{...fileJob, bytes: 10, speed: null, stage: 'verify'}, docsJob]});
    check(jobRow('sample.txt').textContent.includes('正在校验') && !jobRow('sample.txt').textContent.includes('KB/s'),
        'Local verification kept displaying the last download rate');
    storageView.receiveStatus({jobs: [fileJob, docsJob]});
    const stableJob = jobRow('sample.txt'), stableCancel = textButton(stableJob, '取消');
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
    storageView.receiveStatus({jobs: [{...fileJob, lifecycle: 'recovering'}, docsJob]});
    check(stableJob.textContent.includes('正在核实写入进程') && !stableCancel.hidden && !stableCancel.disabled,
        'Recovering transfer lost its state or cancellation action');
    storageView.receiveStatus({jobs: [{...fileJob, lifecycle: 'unknown', lifecycle_error: '无法核实远端进程'}, docsJob]});
    check(stableJob.textContent.includes('无法核实远端进程') && !stableJob.textContent.includes('KB/s') && !stableCancel.hidden,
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
    check(!byId('transferDrawer').textContent.includes('旧结果'), 'Late details replaced the current job');
    textButton(jobRow('docs'), '收起').click();
    panes()[0].querySelector('[aria-label="编辑路径"]').click();
    const address = panes()[0].querySelector('[aria-label="输入目录路径"]');
    address.value = '/work/docs/current';
    address.dispatchEvent(new KeyboardEvent('keydown', {key: 'Enter', bubbles: true}));
    await waitFor(() => row(panes()[0], 'sample.txt')?.dataset.path === '/work/docs/current/sample.txt',
        'Could not open a nested destination while copying');
    const beforeFinish = browseCalls().length;
    const beforeCancel = polls.length;
    textButton(jobRow('docs'), '取消').click();
    await waitFor(() => polls.length > beforeCancel, 'Cancellation did not poll the worker');
    check(calls.filter(c => c.action === 'storage-cancel').at(-1).job === 'new2'
        && !textButton(jobRow('sample.txt'), '取消').disabled, 'Cancellation affected the other job');
    polls.at(-1)({jobs: [fileJob, {...docsJob, phase: 'cancelled'}]});
    await waitFor(() => byId('toast').textContent.includes('已取消'), 'Second copy did not settle');
    await waitFor(() => !byId('pasteBtn').disabled && byId('transferFooter').textContent.includes('1 项进行中'),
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
    check(jobRow('sample.txt') && byId('transferFooter').textContent.includes('1 项进行中'),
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
    check(jobRow('local-same-id').textContent.includes('成员协作接收 4'), 'Lost the completed transfer contribution');
    check(jobRow('local-same-id') && jobRow('remote-same-id'), 'Identical IDs on two owners collapsed into one row');
    storageView.receiveStatus({jobs: [sameRemote, {...sameLocal, phase: 'running'}]});
    check(jobRow('local-same-id').textContent.includes('已完成') && textButton(jobRow('remote-same-id'), '取消'),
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
    textButton(jobRow('remote-same-id'), '取消').click();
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

    byId('cloudBtn').click();
    const cloudPage = document.getElementById('cloud-view'), cloudTable = document.getElementById('cloud-table');
    const dialog = document.getElementById('cloud-policy-dialog');
    await waitFor(() => !cloudPage.hidden && cloudTable.textContent.includes('0 B 可用'), 'Cloud workspace did not preserve zero and unknown capacity');
    check(cloudTable.textContent.includes('今日上传') && cloudTable.textContent.includes('本月下载') &&
        document.getElementById('cloud-details').textContent.includes('近 7 日流量'), 'Cloud periods and history were not presented separately');
    const history = document.querySelector('#cloud-details .history-disclosure');
    history.open = true;
    history.querySelector('summary').focus();
    cloudData.remotes[0].usage.upload.speed = 1024;
    drawCloud();
    check(document.querySelector('#cloud-details .history-disclosure').open &&
        document.activeElement.matches('.history-disclosure summary'), 'A live quota update closed or unfocused the daily history');
    textButton(cloudTable, '设置限额').click();
    check(dialog.open, 'Selected cloud did not open policy editor');
    check(document.getElementById('cloud-reset-zone').value === 'UTC+05:45', 'Editor lost the existing fractional UTC offset');
    dialog.querySelector('[name="upload_day_limit"]').value = '2';
    dialog.querySelector('[name="upload_limit"]').value = '5';
    dialog.querySelector('[name="download_rate"]').value = '1.5';
    document.getElementById('cloud-reset-zone').value = 'UTC-03:30';
    document.getElementById('cloud-reset-time').value = '08:30';
    textButton(dialog, '保存限制').click();
    await waitFor(() => !dialog.open && cloudPolicy.upload_day_limit === 2 * 2 ** 30, 'Cloud policy did not save');
    check(cloudPolicy.upload_limit === 5 * 2 ** 30 && cloudPolicy.download_rate === 1.5 * 2 ** 20 &&
        cloudPolicy.upload_rate === null && cloudPolicy.zone === 'UTC-03:30' && cloudPolicy.reset === '08:30',
        'Cloud policy periods, units or unlimited values are wrong');
    await waitFor(() => !textButton(dialog, '保存限制').disabled, 'First policy save did not finish');
    textButton(cloudTable, '设置限额').click();
    holdPolicy = true;
    textButton(dialog, '保存限制').click();
    await waitFor(() => releasePolicy, 'Policy save did not start');
    document.getElementById('cloud-policy-cancel').click();
    const warmRow = [...cloudTable.querySelectorAll('tr[data-remote]')].find(row => row.dataset.remote === 'warm');
    textButton(warmRow, '设置限额').click();
    check(!textButton(dialog, '保存限制').disabled, 'An older policy request disabled a newly opened editor');
    holdPolicy = false;
    releasePolicy();
    await tick();
    check(dialog.open && document.getElementById('cloud-policy-title').textContent.startsWith('warm'),
        'A previous cloud policy response closed a different editor');
    document.getElementById('cloud-policy-cancel').click();
    cloudQuota = {total: 5 * 2 ** 30, used: 2 ** 30, free: 4 * 2 ** 30, free_estimated: true};
    const cloudRefresh = document.getElementById('cloud-refresh');
    await waitFor(() => !cloudRefresh.disabled, 'Cloud refresh did not finish');
    cloudRefresh.click();
    await waitFor(() => cloudTable.textContent.includes('约 4 GiB 可用'), 'Cloud workspace did not label estimated free space');
    rejectCapacity = '云盘容量探测超时';
    await refreshCloud(true);
    await waitFor(() => cloudTable.textContent.includes(rejectCapacity), 'A failed capacity refresh hid its error behind old quota data');
    check(cloudTable.textContent.includes('约 4 GiB 可用') && cloudTable.textContent.includes('上次采样'),
        'A failed capacity refresh discarded or presented the old quota as fresh');
    rejectCapacity = '';
    await refreshCloud(true);
    await waitFor(() => !cloudTable.textContent.includes('云盘容量探测超时'), 'A successful capacity retry retained its old error');
    document.getElementById('cloud-back-storage').click();
    check(cloudPage.hidden && !byId('view').hidden, 'Cloud management did not return to the storage workspace');
    check(byId('rail').textContent.includes('约 4 GiB 可用'), 'Storage rail did not label estimated free space');
    nav('云盘').click();
    check(panes().some(pane => pane.querySelector('.current-volume').textContent.includes('约 4 GiB 可用')),
        'Open cloud directory did not label estimated free space');

    available = false;
    byId('rail').querySelector('[aria-label="刷新存储位置"]').click();
    await waitFor(() => !byId('error').hidden && byId('error').textContent === '当前设备未提供存储功能', 'Missing unavailable status');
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
    document.getElementById('manage-batch').click();
    const batch = document.getElementById('management-body');
    const installLabel = '安装所选节点的更新';
    await waitFor(() => batch.textContent.includes('等待检查更新'), 'Opening batch management did not read status');
    textButton(batch, '全选').click();
    check(textButton(batch, installLabel).disabled, 'Install was offered before checking the release');
    textButton(batch, '检查更新').click();
    await waitFor(() => !textButton(batch, installLabel).disabled, 'Shared release did not identify eligible nodes');
    check(calls.filter(c => c.action === 'update-catalog').length === 1, 'Batch check fetched release metadata more than once');
    const current = [...batch.querySelectorAll('tr')].find(row => row.textContent.includes('current-peer'));
    check(current.children[3].textContent === '已是最新' && current.children[4].textContent === '—', 'Current node displayed an update');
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
    check(batch.textContent.includes('成员代下载'),'Staged update method was not displayed');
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
    batch.querySelector('[aria-label="实验版版本"]').value=alpha;
    textButton(batch,'检查实验版').click();
    const alphaButton='安装实验版 '+alpha;
    await waitFor(()=>[...batch.querySelectorAll('button')].some(b=>b.textContent===alphaButton&&!b.disabled),
        'Explicit alpha lookup did not identify the compatible target');
    check(calls.filter(c=>c.action==='update-catalog').at(-1).version===alpha,'Alpha lookup lost its exact version');
    check(batch.textContent.includes('需先升级到支持实验版的节点'),'Legacy nodes appeared eligible for alpha');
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
    await waitFor(() => !document.getElementById('mesh-settings').disabled,'No node snapshot');
    [...document.getElementById('workspace-tabs').querySelectorAll('button')].find(b=>b.textContent.trim()==='存储').click();
    const pane=()=>byId('panes').querySelector('.pane');
    const row=name=>[...pane().querySelectorAll('[role="option"]')].find(e=>e.querySelector('.name').textContent===name);
    const nav=name=>[...byId('rail').querySelectorAll('button')].find(b=>b.querySelector('.nlabel')?.textContent===name);
    await waitFor(()=>nav('测试手机'),'Native source is missing');
    check(!byId('rail').textContent.includes('/data'), 'Android capacity leaked into folder navigation');
    storageView.openLocation('remote/slow','');
    storageView.openLocation(phone.id, '/data', phone.connection);
    await waitFor(()=>row('已授权目录'),'Disk shortcut must open the authorized root catalog');
    check(calls.some(p=>p.action==='storage-browse' && p.location.source==='local'),'Home must load while the catalog is pending');
    finishSources();await tick();
    check(row('已授权目录'),'Late catalog reset the active member folder');
    check(pane().querySelector('.phone-folders')?.textContent.includes('开放手机文件夹'),'Missing phone authorization guidance');
    check(!calls.some(p => p.location?.path === '/data'), 'Sent a filesystem path to Android');
    nav('测试手机').click();
    await waitFor(()=>row('已授权目录'),'Native root catalog did not load');
    row('已授权目录').dispatchEvent(new MouseEvent('dblclick',{bubbles:true}));
    await waitFor(()=>row('hello.txt'),'SAF root did not load');
    check(!pane().querySelector('.phone-folders'),'Authorization hint leaked into a folder');
    row('子目录').dispatchEvent(new MouseEvent('dblclick',{bubbles:true}));
    await waitFor(()=>row('inside.txt'),'Child ObjectRef did not load');
    pane().querySelector('[aria-label="上一级"]').click();
    await waitFor(()=>row('hello.txt'),'Object parent navigation failed');
    pane().querySelector('[aria-label="上一级"]').click();
    await waitFor(()=>row('已授权目录'),'Native catalog parent navigation failed');
    row('已授权目录').dispatchEvent(new MouseEvent('dblclick',{bubbles:true}));
    await waitFor(()=>row('hello.txt') && !pane().querySelector('.panel-status').textContent.includes('正在刷新'),'Root re-read did not finish');
    row('hello.txt').click();
    byId('copyBtn').click();
    check(!byId('rail').textContent.includes('/data'), 'Android capacity leaked into folder navigation');
    storageView.openLocation(phone.id, '/data', phone.connection);
    await waitFor(()=>row('已授权目录'),'Disk shortcut must open the authorized root catalog');
    check(calls.some(p=>p.action==='storage-browse' && p.location.source==='local'),'Home must load while the catalog is pending');
    finishSources();await tick();
    check(row('已授权目录'),'Late catalog reset the active member folder');
    check(pane().querySelector('.phone-folders')?.textContent.includes('开放手机文件夹'),'Missing phone authorization guidance');
    check(!calls.some(p => p.location?.path === '/data'), 'Sent a filesystem path to Android');
    nav('测试手机').click();
    await waitFor(()=>row('已授权目录') && !pane().querySelector('.panel-status').textContent.includes('正在刷新'),'Native catalog did not reopen');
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

'use strict';

const storageView = (() => {
    // Only fixed, bundled SVG fragments are parsed as markup.
    const icons = {
        plus: '<path d="M12 5v14M5 12h14"/>',
        x: '<path d="m6 6 12 12M18 6 6 18"/>',
        back: '<path d="m14 5-7 7 7 7M7 12h14"/>',
        forward: '<path d="m10 5 7 7-7 7M17 12H3"/>',
        up: '<path d="m5 10 7-7 7 7M12 3v18"/>',
        refresh: '<path d="M20 7v5h-5M4 17v-5h5M5.5 7a8 8 0 0 1 14 0l.5 5M18.5 17a8 8 0 0 1-14 0L4 12"/>',
        chev: '<path d="m9 6 6 6-6 6"/>',
        down: '<path d="m6 9 6 6 6-6"/>',
        search: '<circle cx="10.5" cy="10.5" r="6.5"/><path d="m16 16 4.5 4.5"/>',
        edit: '<path d="m5 15 10-10 4 4L9 19H5v-4ZM13 7l4 4"/>',
        copy: '<rect x="8" y="8" width="12" height="13" rx="2"/><path d="M16 8V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v11a2 2 0 0 0 2 2h3"/>',
        paste: '<rect x="5" y="5" width="14" height="16" rx="2"/><rect x="9" y="3" width="6" height="4" rx="1"/><path d="M9 12h6m-6 4h6"/>',
        sort: '<path d="M7 4v16m-3-3 3 3 3-3M17 20V4m-3 3 3-3 3 3"/>',
        list: '<path d="M8 5h12M8 12h12M8 19h12M4 5h.01M4 12h.01M4 19h.01" stroke-width="1.9"/>',
        grid: '<rect x="3" y="3" width="7" height="7" rx="1"/><rect x="14" y="3" width="7" height="7" rx="1"/><rect x="3" y="14" width="7" height="7" rx="1"/><rect x="14" y="14" width="7" height="7" rx="1"/>',
        split: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M12 4v16"/>',
        sidebar: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M9 4v16M5.5 8h1M5.5 12h1"/>',
        transfer: '<path d="M4 8h15m-4-4 4 4-4 4M20 16H5m4-4-4 4 4 4"/>',
        arrow: '<path d="M3 12h17m-6-6 6 6-6 6"/>',
        check: '<path d="m5 12 4 4 10-10"/>',
        home: '<path d="m3 10 9-7 9 7M5 9v12h14V9M10 21v-7h4v7"/>',
        desktop: '<rect x="3" y="4" width="18" height="13" rx="1.5"/><path d="M12 17v4M8 21h8"/>',
        download: '<path d="M12 3v12m-5-5 5 5 5-5M4 16v4h16v-4"/>',
        empty: '<path d="M3 6h7l2 3h9v12H3z"/>',
        offline: '<path d="M3 6h18v12H3zM8 21h8m-4-3v3M8 9l8 6m0-6-8 6"/>',
        folder: '<path d="M2.5 6h7l2.1 2h9.9v12H2.5z"/><path class="folderfront" d="M2.5 10h19l-1.2 10H3.4z"/>',
        file: '<path d="M6 2.5h8l5 5V21H6z"/><path class="filefold" d="M14 2.5v5h5z"/><path class="filedetail" d="M9 12h7m-7 3h7m-7 3h4"/>',
        archive: '<path d="M6 2.5h8l5 5V21H6z"/><path class="filefold" d="M14 2.5v5h5z"/><path class="filedetail" d="M12 4v2m0 2v2m0 2v2m0 2v2" stroke-width="2"/>',
        imagefile: '<path d="M6 2.5h8l5 5V21H6z"/><path class="filefold" d="M14 2.5v5h5z"/><circle cx="10" cy="12" r="1.4"/><path class="filedetail" d="m7 18 4-4 2 2 2-3 3 5"/>',
        codefile: '<path d="M6 2.5h8l5 5V21H6z"/><path class="filefold" d="M14 2.5v5h5z"/><path class="filedetail" d="m10 11-2 3 2 3m5-6 2 3-2 3m-2-6-2 6"/>',
        drive: '<path d="m5 5-3 10v5h20v-5L19 5z"/><path d="M2 15h20"/><circle class="light" cx="17.5" cy="17.5" r="1.25"/>',
        computer: '<rect class="screen" x="2.5" y="3.5" width="19" height="13" rx="1.5"/><path d="M12 16.5v4m-5 0h10"/>',
        cloud: '<path d="M6.4 19a4.8 4.8 0 0 1-.8-9.5 6.5 6.5 0 0 1 12.7-.6A5.1 5.1 0 0 1 18 19z"/>',
    };
    const ui = name => $('storage-' + name);
    const columns = {name: '名称', type: '类型', size: '大小', modified: '修改时间'};
    const statusLabels = {online: '在线', offline: '连接失败', unknown: '状态待确认', configured: '已配置'};
    const phaseLabels = {running: '复制中', complete: '已完成', cancelled: '已取消', error: '失败'};
    const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];
    const number = new Intl.NumberFormat('zh-CN', {maximumFractionDigits: 1});
    const tabs = [];
    let primary, secondary, active;
    let sources = [], jobs = new Map(), clipboard = null;
    let runningCount = 0, localRunningCount = 0;
    const submittedJobs = new Map(); // stable task key → selected destination
    const seenDirectoryChanges = new Set();
    let started = false, available = false, loadingSources = false, copying = false, drawerOpen = false;
    const collapsedRoots = new Set();
    let pendingLocation = null, cloudMetadata = new Map();
    let initializedRoots = false;
    let nextStatus = 0, statusRequest = 0, detail = null, statusStream = false;
    let statusError = '', receivedStatus = false, needsStatusRead = false;
    let readbackIds = [];
    const cancelling = new Set();
    let drawerDom = null, renderedClipboard = null, renderedService = '';
    const drawerRows = new Map();
    let deviceSnapshot = null, deviceEpoch = 0, loadedSources = false;
    let inflightBrowses = 0;
    const MAX_BROWSES = 4;
    // A page is scoped to the complete browse request, including the pairing
    // lifetime and cursor. Keep only a small, session-memory LRU, never disk.
    const PAGE_CACHE_LIMIT = 48, PAGE_CACHE_BYTES = 4 * 1024 * 1024;
    const PAGE_CACHE_AGE = 300000;
    const pageCache = new Map(), pendingReads = new Map(), warmQueue = new Map(), nativeAliases = new Map();
    const activeReads = new Set();
    let pageBytes = 0, warming = false;
    let queuedProject = null, projectInflight = 0;


    function icon(name, className = '') {
        const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
        svg.setAttribute('viewBox', '0 0 24 24');
        svg.setAttribute('aria-hidden', 'true');
        if (className) svg.setAttribute('class', className);
        svg.innerHTML = icons[name];
        return svg;
    }

    function glyph(name) {
        const wrapper = create('span', '', 'glyph ' + name);
        wrapper.append(icon(name));
        return wrapper;
    }

    function iconButton(name, label, action, className = 'iconbtn') {
        const control = button('', action, className);
        control.title = label;
        control.setAttribute('aria-label', label);
        control.append(icon(name));
        return control;
    }

    function setLabel(control, name, text, caret = false) {
        if (control.dataset.label === text) return;
        control.dataset.label = text;
        control.replaceChildren(icon(name), create('span', text));
        if (caret) control.append(icon('down', 'tiny'));
    }

    function setText(element, value) {
        const text = String(value);
        if (element.textContent !== text) element.textContent = text;
    }

    function bytes(size) {
        if (!(size >= 0) || size == null) return '—';
        let unit = 0;
        while (size >= 1024 && unit < units.length - 1) { size /= 1024; unit++; }
        return number.format(size) + ' ' + units[unit];
    }

    function fileKind(entry) {
        if (entry.directory) return ['folder', '文件夹'];
        const ext = entry.type || '';
        if (['zip', 'gz', '7z', 'tar', 'rar'].includes(ext)) return ['archive', ext.toUpperCase() + ' 压缩文件'];
        if (['png', 'jpg', 'jpeg', 'gif', 'svg', 'webp'].includes(ext)) return ['imagefile', ext.toUpperCase() + ' 图像'];
        if (['py', 'js', 'css', 'ts', 'json', 'html'].includes(ext)) return ['codefile', ext.toUpperCase() + ' 文件'];
        if (ext === 'txt') return ['file', '文本文档'];
        if (ext === 'md') return ['file', 'Markdown 文件'];
        return ['file', ext ? ext.toUpperCase() + ' 文件' : '文件'];
    }

    function notify(message, tone = 'good') {
        ui('toast').textContent = message;
        window.WeviarUI.toast(message, tone);
    }

    const samePath = (a, b) => a && b && a.source === b.source && a.path === b.path && JSON.stringify(a.object || null) === JSON.stringify(b.object || null) && !!a.native_path === !!b.native_path;
    const same = (a, b) => samePath(a, b) && a.connection === b.connection;
    const findSource = pane => sources.find(item => item.id === pane?.location.source);
    const boundSource = source => source?.kind === 'peer' || source?.kind === 'native' || source?.id.startsWith('cloud/');
    const defaultLocation = source => ({source: source.id, path: source.object_storage ? '' : source.path,
        ...(boundSource(source) ? {connection: source.connection} : {})});
    const validLocation = (location, project = false) => {
        const source = (project ? deviceSnapshot : sources)?.find(item => item.id === location?.source);
        return !!source && (!boundSource(source) || (!!source.connection && source.connection === location.connection));
    };
    const visible = pane => pane === primary || pane === secondary;
    const other = () => active === secondary ? primary : secondary;
    const ready = pane => Boolean(available && pane?.result && !pane.loading && !pane.error && validLocation(pane.location)
        && !(findSource(pane)?.id.startsWith('cloud/') && findSource(pane)?.status==='offline'));
    const copyDestination = pane => ready(pane) && (!pane.result.object_storage || !!pane.location.object);
    const ownerOf = job => job.owner_device ? job.owner : job.task_owner;
    const jobKey = job => {
        const owner=ownerOf(job);
        return JSON.stringify([job.owner_device?'remote':'local',owner?.device||job.owner_device||'',
            owner?.account||'',owner?.member||'',owner?.incarnation||'',job.id ?? job.job]);
    };
    const jobRequest = job => ({job:job.id,task_scope:job.owner_device?'remote':'local',
        ...(ownerOf(job)?{owner:ownerOf(job)}:{})});
    const awaitingStatus = () => [...submittedJobs.keys()].some(key => !jobs.has(key));
    const busy = (source,destination,executor) => {
        const ids=[source?.source||'',destination?.source||''];
        const remoteCloud=ids.some(id=>id.startsWith('cloud/'));
        const localOnly=ids.some(id=>id.startsWith('remote/'))||(!remoteCloud&&ids[1]==='local')||ids.some(id=>!id);
        return copying || awaitingStatus() || ((executor ? executor==='local' : localOnly) && localRunningCount >= 2);
    };
    const sourceIcon = source => source?.kind === 'remote' ? 'cloud' : 'computer';
    const entryLocation = (pane, entry) => entry.object
        ? {source:pane.location.source, connection:pane.location.connection, object:entry.object}
        : {...pane.location, path:entry.path, ...(entry.object_id ? {object_id:entry.object_id} : {})};
    const canonicalLocation = (location, result) => result.object_storage ? {...result.location} : {...location, path:result.path};
    const parentLocation = pane => pane.result?.object_storage
        ? (pane.location.object ? pane.nativeParents.get(JSON.stringify(pane.location.object)) || defaultLocation(findSource(pane)) : null)
        : (pane.result && pane.result.parent !== pane.location.path ? {...pane.location, path:pane.result.parent} : null);
    const title = pane => (pane.location.object && pane.nativeNames?.get(JSON.stringify(pane.location.object))) || pane.result?.breadcrumbs?.at(-1)?.name || pane.location.path || findSource(pane)?.name || '目录';

    function listingPayload(location, query = '', sort = 'name', order = 'asc', after = null) {
        return {action: 'storage-browse', location: {...location}, after, query, sort, order};
    }

    function listingKey(payload) {
        const {location, after, query, sort, order} = payload;
        return JSON.stringify([location.source, location.path, location.object || null, !!location.native_path, location.connection || '', query, sort, order, after, !!payload.project_directory]);
    }

    function forgetPage(key) {
        const item = pageCache.get(key);
        if (item) { pageBytes -= item.weight; pageCache.delete(key); }
    }

    const aliasKey = location => JSON.stringify([location.source, location.connection || '', location.path]);

    function rememberAlias(location, canonical) {
        const key = aliasKey(location);
        nativeAliases.delete(key);
        nativeAliases.set(key, {location:canonical, at:Date.now()});
        while (nativeAliases.size > PAGE_CACHE_LIMIT * 2)
            nativeAliases.delete(nativeAliases.keys().next().value);
    }

    function aliasFor(location) {
        if (!location?.native_path) return location;
        const key = aliasKey(location), alias = nativeAliases.get(key);
        if (!alias || Date.now() - alias.at >= PAGE_CACHE_AGE) {
            nativeAliases.delete(key);
            return null;
        }
        return alias.location;
    }

    function cachedPage(payload, project = !!payload.project_directory) {
        if (!validLocation(payload.location, project)) return null;
        const canonical = aliasFor(payload.location);
        if (!canonical) return null;
        payload = {...payload, location:canonical};
        // Either view can preview the listing. Only the project response
        // from the current request verifies the native path for registration.
        const keys = [listingKey(payload), listingKey({...payload, project_directory: !payload.project_directory})];
        let latest = null;
        for (const key of keys) {
            const item = pageCache.get(key);
            if (!item) continue;
            if (Date.now() - item.at >= PAGE_CACHE_AGE) forgetPage(key);
            else if (!latest || item.at > latest[1].at) latest = [key, item];
        }
        if (!latest) return null;
        const [key, item] = latest;
        pageCache.delete(key);
        pageCache.set(key, item);
        return item;
    }

    function rememberPage(payload, result) {
        const weight = JSON.stringify(result).length * 2;
        if (weight > PAGE_CACHE_BYTES) return;
        const key = listingKey(payload);
        forgetPage(key);
        pageCache.set(key, {location: payload.location, result, weight, at: Date.now()});
        pageBytes += weight;
        while (pageBytes > PAGE_CACHE_BYTES || pageCache.size > PAGE_CACHE_LIMIT) {
            forgetPage(pageCache.keys().next().value);
        }
    }

    function invalidatePages(predicate = () => true, pendingPredicate = predicate) {
        // Keep unrelated in-flight reads and warm requests reusable. A native
        // request can resolve to a different display path, so the caller may
        // also invalidate unresolved reads in the affected source.
        const affects = location => predicate(location) || pendingPredicate(location) ||
            (location.native_path && !!aliasFor(location) && predicate(aliasFor(location)));
        for (const entry of activeReads) {
            if (entry.invalidated) continue;
            if (!affects(entry.location)) {
                // Check the server's eventual canonical path too. This covers
                // paths whose normalization was not known at dispatch time.
                entry.invalidations.push(predicate);
                if (entry.invalidations.length <= 32) continue;
            }
            entry.invalidated = true;
            if (pendingReads.get(entry.key) === entry) pendingReads.delete(entry.key);
        }
        for (const [key, item] of pageCache) if (predicate(item.location)) forgetPage(key);
        for (const [key, alias] of nativeAliases) if (predicate(alias.location)) nativeAliases.delete(key);
        for (const [key, item] of warmQueue) if (affects(item.payload.location)) warmQueue.delete(key);
        document.dispatchEvent(new CustomEvent('wevia-directory-invalidated', {detail: affects}));
    }

    function readListing(payload, refresh = false, project = !!payload.project_directory) {
        const key = listingKey(payload);
        if (!refresh && pendingReads.has(key)) return pendingReads.get(key).request;
        const location = payload.location;
        const entry = {key, location, invalidated:false, invalidations:[]};
        activeReads.add(entry);
        entry.request = api({...payload, ...(refresh ? {refresh: true} : {})}).then(result => {
            if (!validLocation(location, project) || (location.connection && result.connection !== location.connection))
                throw new Error('存储连接已变更，请重新浏览并选择文件。');
            if ((!result.object_storage && typeof result.path !== 'string') || !Array.isArray(result.entries))
                throw new Error('目录响应无效。');
            const canonical = canonicalLocation(location, result);
            delete canonical.native_path;
            // Invalidated replies must not become a fresh verification in
            // either view, even when their connection token is still valid.
            if (entry.invalidated || entry.invalidations.some(matches => matches(canonical)))
                throw new Error('目录内容已变更，请重新读取。');
            // Native aliases are only preview hints. Every foreground
            // request still resolves the real path and checks its connection.
            if (!location.native_path) rememberPage(payload, result);
            if (location.native_path || location.path !== result.path)
                rememberPage({...payload, location:canonical}, result);
            if (location.native_path) rememberAlias(location, canonical);
            if (typeof result.native_path === 'string' && result.native_path)
                rememberAlias({...location, path:result.native_path}, canonical);
            return result;
        }).finally(() => {
            activeReads.delete(entry);
            if (pendingReads.get(key) === entry) pendingReads.delete(key);
        });
        pendingReads.set(key, entry);
        return entry.request;
    }

    function projectDirectory(location, after, current) {
        const payload = {...listingPayload(location, '', 'name', 'asc', after), project_directory: true};
        const preview = cachedPage(payload)?.result;
        const response = new Promise((resolve, reject) => {
            // Like a pane, retain at most two active reads and only the latest
            // queued navigation; obsolete requests never take a new slot.
            if (queuedProject) queuedProject.reject(new Error('目录选择已变更。'));
            queuedProject = {payload, current, resolve, reject};
            pumpBrowses();
        });
        return {preview, response};
    }

    function pumpProject() {
        const job = queuedProject;
        if (!job) return;
        if (!job.current() || !validLocation(job.payload.location, true)) {
            queuedProject = null;
            job.reject(new Error('目录选择或设备连接已变更。'));
            return;
        }
        const shared = pendingReads.has(listingKey(job.payload));
        if (projectInflight >= 2 || (!shared && inflightBrowses >= MAX_BROWSES)) return;
        queuedProject = null;
        projectInflight++;
        if (!shared) inflightBrowses++;
        readListing(job.payload).then(job.resolve, job.reject).finally(() => {
            projectInflight--;
            if (!shared) inflightBrowses--;
            pumpBrowses();
        });
    }

    function warmAvailable(location, project) {
        const source = (project ? deviceSnapshot : sources)?.find(s => s.id === location.source);
        return (project ? $('project-picker')?.open : available) &&
            validLocation(location, project) && source?.status !== 'offline';
    }

    function queueWarm(location, priority = false, project = false) {
        if (!warmAvailable(location, project)) return;
        // A project hover and a click share the exact in-flight request,
        // including the current native-path verification. Completed previews
        // never authorize registration without a fresh foreground response.
        const payload = {...listingPayload(location), ...(project ? {project_directory:true} : {})};
        const key = listingKey(payload);
        const cached = cachedPage(payload, project);
        if ((cached && Date.now() - cached.at < 10000) || pendingReads.has(key)) return;
        const item = {payload, project};
        warmQueue.delete(key);
        if (priority) {
            const rest = [...warmQueue];
            warmQueue.clear(); warmQueue.set(key, item);
            for (const [k, v] of rest) warmQueue.set(k, v);
        } else warmQueue.set(key, item);
        while (warmQueue.size > 8) warmQueue.delete([...warmQueue.keys()].at(-1));
        pumpWarm();
    }

    function hintWarm(element, location, project = false) {
        let timer;
        element.addEventListener('pointerenter', () => {
            timer = setTimeout(() => {
                if (element.isConnected) queueWarm(location, true, project);
            }, 120);
        });
        element.addEventListener('pointerleave', () => clearTimeout(timer));
    }

    function pumpWarm() {
        // At most one speculative read, shared by the explorer and project
        // picker. An unopened explorer need not initialize its entire UI.
        if (warming || queuedProject || document.hidden || inflightBrowses >= MAX_BROWSES - 1) return;
        while (warmQueue.size) {
            const [key, {payload, project}] = warmQueue.entries().next().value;
            warmQueue.delete(key);
            if ((!project && ui('view').hidden) ||
                !warmAvailable(payload.location, project) || pendingReads.has(key)) continue;
            const cached = cachedPage(payload, project);
            if (cached && Date.now() - cached.at < 10000) continue;
            warming = true; inflightBrowses++;
            readListing(payload, false, project).catch(() => {}).finally(() => {
                warming = false; inflightBrowses--; pumpBrowses();
            });
            break;
        }
    }

    function makePane(location) {
        return {location, history: [location], index: 0, view: 'list', sort: 'name', order: 'asc',
            query: '', selected: null, result: null, loading: false, error: '', request: 0,
            timer: null, cursors: [null], dom: null, invalid: false, inflight: 0, requested: 0, disposed: false, refreshLocation: null, nativeParents: new Map(), nativeNames: new Map()};
    }

    function clearSelection(pane) {
        pane.selected = null;
        if (visible(pane) && pane.dom) drawSelection(pane);
        toolbar();
    }

    function resetPage(pane) {
        pane.cursors = [null];
        pane.selected = null;
        pane.result = null;
        pane.error = '';
    }

    function browse(pane, refresh = false) {
        if (pane.disposed) return;
        if (refresh) pane.refreshLocation = pane.location;
        clearTimeout(pane.timer);
        pane.timer = null;
        pane.invalid = false;
        ++pane.request;
        pane.error = '';
        pane.loading = true;
        pane.selected = null;
        const payload = listingPayload(pane.location, pane.query, pane.sort, pane.order, pane.cursors.at(-1));
        // Show exactly this page immediately; never display another directory
        // as the new one. Copy/paste stays disabled until the server confirms.
        pane.result = cachedPage(payload)?.result || null;
        if (refresh) {
            const canonical = aliasFor(payload.location);
            const matches = location => same(location, payload.location) || same(location, canonical);
            invalidatePages(matches, location => matches(location) || (location.native_path &&
                location.source === payload.location.source && location.connection === payload.location.connection));
        }
        if (visible(pane)) updatePane(pane);
        pumpBrowses();
    }

    function pumpBrowses() {
        // A newer navigation may overtake one slow obsolete read. Retain
        // the global bound and at most two requests per pane, even if a
        // tab is closed before its old request actually finishes.
        pumpProject();
        for (const pane of new Set([active, primary, secondary, ...tabs])) {
            if (inflightBrowses >= MAX_BROWSES) break;
            if (pane && !pane.disposed && pane.loading && pane.requested !== pane.request &&
                pane.inflight < 2 && pane.timer === null) runBrowse(pane);
        }
        pumpWarm();
    }

    async function runBrowse(pane) {
        pane.inflight++;
        inflightBrowses++;
        const request = pane.request;
        pane.requested = request;
        const location = {...pane.location};
        const refresh = same(location, pane.refreshLocation);
        const payload = listingPayload(location, pane.query, pane.sort, pane.order, pane.cursors.at(-1));
        pane.refreshLocation = null;
        let unchanged = false;
        try {
            if (!available || !validLocation(location)) throw new Error('此存储位置目前不可用，请重新选择。');
            const result = await readListing(payload, refresh);
            if (request !== pane.request || pane.disposed) return;
            if (!validLocation(location) || (location.connection && result.connection !== location.connection)) {
                throw new Error('存储连接已变更，请重新浏览并选择文件。');
            }
            unchanged = Boolean(pane.result && !location.native_path && location.path === result.path &&
                JSON.stringify(pane.result) === JSON.stringify(result));
            if (!unchanged) {
                const selected = pane.selected;
                const matching = selected && !selected.path_error ? result.entries.filter(entry =>
                    entry.path === selected.path && entry.object_id === selected.object_id && JSON.stringify(entry.object || null) === JSON.stringify(selected.object || null) &&
                    entry.directory === selected.directory && !entry.path_error) : [];
                pane.selected = matching.length === 1 ? matching[0] : null;
                pane.result = result;
            }
            pane.location = canonicalLocation(location, result);
            delete pane.location.native_path;
            pane.history[pane.index] = pane.location;
        } catch (error) {
            if (request !== pane.request || pane.disposed) return;
            // Retain a cached page on a failed refresh, visibly marked stale.
            // No write or file selection for copying can use that result.
            if (!validLocation(location)) pane.result = null;
            pane.error = error.message;
        } finally {
            pane.inflight--;
            inflightBrowses--;
            if (request === pane.request && !pane.disposed) {
                pane.loading = false;
                if (visible(pane)) {
                    if (unchanged && pane.dom) {
                        pane.dom.up.disabled = !parentLocation(pane);
                        drawSelection(pane); toolbar();
                    } else {
                        const scroll = pane.dom?.area.scrollTop || 0;
                        updatePane(pane);
                        if (pane.dom) pane.dom.area.scrollTop = scroll;
                    }
                }
            }
            pumpBrowses();
        }
    }

    function navigate(pane, location, record = true) {
        if (!pane || !location) return;
        pendingLocation = null;
        if (record && !same(location, pane.location)) {
            pane.history.splice(pane.index + 1, Infinity, location);
            pane.index = pane.history.length - 1;
        }
        pane.location = location;
        pane.query = '';
        resetPage(pane);
        const previous = pane.dom?.section;
        if (previous) previous.replaceWith(buildPane(pane, pane === secondary ? 1 : 0));
        browse(pane);
    }

    function step(pane, offset) {
        const index = pane.index + offset;
        if (index < 0 || index >= pane.history.length) return;
        pane.index = index;
        navigate(pane, pane.history[index], false);
    }

    function addTab() {
        if (!active) return;
        primary = makePane({...active.location});
        tabs.push(primary);
        active = primary;
        mountPanes();
        browse(primary);
    }

    function discard(pane) {
        pane.disposed = true;
        pane.request++;
        clearTimeout(pane.timer);
        pane.timer = null;
        pane.dom = null;
    }

    function closeTab(pane) {
        if (tabs.length === 1) return;
        const index = tabs.indexOf(pane);
        tabs.splice(index, 1);
        discard(pane);
        if (primary === pane) switchTab(tabs[Math.min(index, tabs.length - 1)]);
        else renderTabs();
    }

    function switchTab(pane) {
        primary = active = pane;
        mountPanes();
        if (pane.invalid) browse(pane);
    }

    function toggleSplit() {
        if (!primary) return;
        if (secondary) {
            discard(secondary);
            secondary = null;
            active = primary;
            mountPanes();
        } else {
            const source = sources.find(s => s.id !== primary.location.source && s.status !== 'offline');
            secondary = makePane(source ? defaultLocation(source) : {...primary.location});
            mountPanes();
            browse(secondary);
        }
    }

    function focusPane(pane) {
        if (pane === active) return;
        active = pane;
        for (const item of [primary, secondary].filter(Boolean)) drawSelection(item);
        highlightRail();
        toolbar();
    }

    function withDeviceSnapshot(list, devices) {
        const local = list.find(source => source.id === 'local');
        return [...devices.map(source => source.id === 'local' ? {...local, ...source, baseRoots: local?.baseRoots || source.baseRoots, roots: [...new Set([...(local?.baseRoots || []), ...(source.roots || [])])]} : source),
            ...list.filter(source => source.kind === 'remote' && (!source.owner_device ||
                devices.some(device => device.id === 'peer/' + source.owner_device && device.connection === source.connection)))];
    }

    function reconcileSources(next, usable, reload = false) {
        const previous = sources;
        const availabilityChanged = available !== usable;
        sources = next;
        available = usable;
        if (reload || (previous.length && availabilityChanged)) invalidatePages();
        else {
            const changedSources = new Set(previous.filter(old => {
                const current = next.find(s => s.id === old.id);
                return !current || (boundSource(old) && old.connection !== current.connection);
            }).map(old => old.id));
            if (changedSources.size) invalidatePages(location => changedSources.has(location.source));
        }
        if (clipboard && (!available || !validLocation(clipboard.source))) clipboard = null;
        let rebuild = false;
        if (!primary && sources.length) {
            primary = active = makePane(defaultLocation(sources[0]));
            primary.invalid = true;
            tabs.push(primary);
            rebuild = true;
        }
        for (const pane of [...tabs, secondary].filter(Boolean)) {
            const source = findSource(pane);
            const old = previous.find(item => item.id === pane.location.source);
            const changed = !!source && boundSource(source) && source.connection !== pane.location.connection;
            if (changed) {
                // Paths (including history) are scoped to the pairing they came from.
                pane.location = defaultLocation(source);
                pane.history = [pane.location];
                pane.index = 0;
                pane.query = '';
            }
            if (!(reload || changed || availabilityChanged || Boolean(old) !== Boolean(source))) continue;
            pane.request++;
            clearTimeout(pane.timer);
            pane.timer = null;
            resetPage(pane);
            pane.loading = false;
            pane.invalid = available && validLocation(pane.location);
            if (!pane.invalid) pane.error = '此存储位置目前不可用，请重新选择。';
            if (visible(pane)) rebuild = true;
        }
        if (rebuild) mountPanes();
        else {
            renderTabs();
            renderRail();
            toolbar();
            // A rename/probe is metadata only: do not rebuild the file list,
            // cancel a search or reset scroll/selection just to update a label.
            for (const pane of [primary, secondary].filter(Boolean)) {
                if (!pane.dom) continue;
                if (!pane.dom.address.querySelector('input')) drawAddress(pane);
                drawCapacity(pane);
            }
        }
        for (const pane of [primary, secondary].filter(Boolean)) if (pane.invalid) browse(pane);
    }

    function annotateDevices(list, panel) {
        return list.map(source => {
            // Android capacity rows describe a partition, never an authorized root.
            if (source.object_storage) return {...source, path:'', volumes:[], baseRoots:[], roots:[], shortcuts:[]};
            if (source.kind === 'remote') return source;
            const peer = source.id.startsWith('peer/') ? panel?.peers?.find(p => 'peer/' + p.endpoint === source.id) : null;
            const sample = source.kind === 'local' ? panel?.local_resources : peer?.result?.resources || peer?.last_resources;
            const windows = (source.platform || (source.kind === 'local' ? panel?.local?.platform : peer?.result?.node?.platform)) === 'windows';
            const stale = !sample || !Number.isFinite(sample.sampled_at) ||
                Math.abs(Date.now() / 1000 - sample.sampled_at) > 60 ||
                (source.id.startsWith('peer/') && (!peer?.result?.resources || !fresh(peer)));
            const volumes = (sample?.disks || []).map(d => {
                const path = source.id.startsWith('peer/') && windows ? '/' + d.path.replace(/\\/g, '/').replace(/^\/+/, '') : d.path;
                return {...d, display: d.path, path};
            });
            const baseRoots = source.baseRoots || source.roots || [];
            const roots = [...new Set([...baseRoots, ...volumes.map(v => v.path)])];
            return {...source, volumes, roots, baseRoots, resource_stale: stale};
        });
    }

    function syncDevices(panel) {
        if (!Array.isArray(panel.storage_devices)) return;
        const next = annotateDevices(panel.storage_devices, panel);
        if (JSON.stringify(deviceSnapshot) === JSON.stringify(next)) return;
        const changed = new Set((deviceSnapshot || []).filter(old => {
            const current = next.find(s => s.id === old.id);
            return !current || old.connection !== current.connection;
        }).map(old => old.id));
        if (changed.size) invalidatePages(location => changed.has(location.source));
        deviceSnapshot = next;
        deviceEpoch++;
        if (started && loadedSources) reconcileSources(withDeviceSnapshot(sources, deviceSnapshot), available);
        else if (started) mountDevices();
    }

    function memberClouds(rows) {
        return rows.filter(row => row.source_id?.startsWith('cloud/')).map(row => ({
            id:row.source_id,kind:'remote',name:row.label||row.remote_name,path:'',
            remote_name:row.remote_name,owner_device:row.owner_device,owner_name:row.owner_name,
            connection:row.connection,status:row.stale?'offline':'configured',roots:[''],shortcuts:[]
        })).filter(source => !deviceSnapshot || deviceSnapshot.some(device =>
            device.id==='peer/'+source.owner_device && device.connection===source.connection));
    }

    function showPendingLocation() {
        if (!pendingLocation || !active) return;
        const target = pendingLocation;
        pendingLocation = null;
        openStorageLocation(target.source, target.path, target.connection, target.nativePath);
    }

    function mountDevices() {
        if (loadedSources || !deviceSnapshot?.some(s => s.id === 'local')) return;
        // The panel already owns the home directory and current member generations.
        // A slow cloud catalog must never prevent the first local browse.
        reconcileSources([...deviceSnapshot, ...memberClouds([...cloudMetadata.values()])], true);
        loadedSources = true;
        showPendingLocation();
    }

    async function loadSources(refresh = false) {
        if (loadingSources) return;
        const epoch = deviceEpoch;
        loadingSources = true;
        mountDevices();
        renderRail();
        toolbar();
        const controller = new AbortController();
        const timeout = setTimeout(() => controller.abort(), 15000);
        try {
            const data = await api({action:'storage-sources', refresh, include_member_clouds:false}, {signal:controller.signal});
            let next = annotateDevices(data.sources, snapshot);
            if (epoch !== deviceEpoch && deviceSnapshot) next = withDeviceSnapshot(next, deviceSnapshot);
            // The summary can arrive before or after this response. Merge by ID
            // without losing current local shortcuts or a user's active tab.
            const remote = memberClouds([...cloudMetadata.values()]);
            if (remote.length) next = [...next.filter(s => !s.id.startsWith('cloud/')), ...remote];
            const usable = data.available || remote.some(s => s.status !== 'offline');
            show('storage-error', data.warning || (!usable ? '此设备尚无 Rclone，请安装后刷新存储位置。' : ''));
            reconcileSources(next, usable, refresh && loadedSources);
            loadedSources = true;
        } catch (error) {
            show('storage-error', (controller.signal.aborted ? '读取存储位置超时。' : error.message) + ' 可点击「刷新存储位置」重试。');
        } finally {
            clearTimeout(timeout);
            loadingSources = false;
            showPendingLocation();
            renderRail();
            toolbar();
        }
    }

    function renderTabs() {
        const nodes = tabs.map(pane => {
            const tab = create('div', '', 'tab' + (pane === primary ? ' active' : ''));
            const source = findSource(pane);
            const label = button((source?.name || pane.location.source) + ' · ' + title(pane),
                () => switchTab(pane), 'tabname');
            label.title = pane.location.path || source?.name || '';
            const close = iconButton('x', '关闭标签页', () => closeTab(pane), 'tabclose');
            close.disabled = tabs.length === 1;
            tab.append(glyph(source?.kind === 'remote' ? 'cloud' : 'folder'), label, close);
            return tab;
        });
        ui('tabs').replaceChildren(...nodes);
        ui('newTab').disabled = !active;
    }

    function normalizeDiskPath(source, path) {
        let value = String(path || '');
        if (source?.platform === 'windows') value = value.replace(/\\/g, '/').replace(/^\/([a-z]:)/i, '$1').toLowerCase();
        return value.replace(/\/+$/, '') || '/';
    }
    function findVolume(source,path) {
        const p=normalizeDiskPath(source,path);
        return [...(source?.volumes||[])].sort((a,b)=>b.path.length-a.path.length).find(v=>{
            const root=normalizeDiskPath(source,v.path);
            return root==='/'?p.startsWith('/'):p===root||p.startsWith(root+'/');
        });
    }
    function exactVolume(source,path) {
        return (source?.volumes||[]).find(v=>normalizeDiskPath(source,v.path)===normalizeDiskPath(source,path));
    }
    function capacityInfo(source,path,exact=false){
        if(source?.kind==='remote'){
            const c=cloudMetadata.get(source.id.startsWith('cloud/') ? source.id : source.id.slice(7)),q=c?.quota||{};
            return {name:source.name,total:q.total,used:q.used,available:q.free,
                freeEstimated:q.free_estimated,cloud:c,stale:source.status==='offline'||c?.capacity_stale||c?.stale};
        }
        const volume=exact?exactVolume(source,path):findVolume(source,path);
        return volume?{...volume,stale:source.resource_stale || source.status==='offline'}:null;
    }
    function volumeLabel(volume) {
        const path = volume.display || volume.path;
        return volume.name && volume.name !== path ? path + ' · ' + volume.name : path;
    }

    function railCapacity(info,label){
        const body=create('div','','nav-capacity-body');
        body.append(create('span',label,'nlabel'));
        if(Number.isFinite(info.total)&&info.total>0)body.append(bar(info.used,info.total,'容量占用'));
        const available = availableSpaceText(info.available, info.freeEstimated);
        const total = Number.isFinite(info.total) ? ' / ' + resourceBytes(info.total) : '';
        body.append(create('span', available + total, 'capacity-hint'));
        if(info.stale)body.append(create('span','上次采样','capacity-hint'));
        if(info.cloud&&quotaPressure(info.cloud))body.append(create('span','日/月额度接近上限','capacity-hint limit-text'));
        return body;
    }
    function drawCapacity(pane) {
        if (!pane.dom) return;
        const source = findSource(pane);
        const info = capacityInfo(source, pane.location.path);
        const root = pane.dom.capacity;
        const cloud = info?.cloud;
        const stamp = JSON.stringify([source?.id, source?.name, source?.status, info && [
            info.name, info.display, info.path, info.total, info.used, info.available, info.freeEstimated, info.stale,
            cloud && [cloud.name, cloud.usage.upload.today, cloud.usage.download.today, cloud.policy.upload_day_limit,
                cloud.policy.download_day_limit, cloud.usage.upload.day_remaining, cloud.usage.download.day_remaining, quotaPressure(cloud)]
        ]]);
        if (pane.dom.capacityStamp === stamp) return;
        pane.dom.capacityStamp = stamp;
        const focusedQuota = document.activeElement?.matches('.quota-shortcut') && root.contains(document.activeElement);
        if (!info) {
            root.replaceChildren(create('strong', source?.name || pane.location.source),
                create('span', source?.status === 'offline' ? '设备离线' : '容量未知'));
            return;
        }
        const isCloud = source.kind === 'remote';
        const label = create('strong', isCloud ? source.name : volumeLabel(info), 'volume-name');
        label.title = label.textContent;
        const free = create('span', availableSpaceText(info.available, info.freeEstimated));
        free.title = '已用 ' + resourceBytes(info.used) + ' / 总量 ' + resourceBytes(info.total);
        root.replaceChildren(label);
        if (info.total > 0 && Number.isFinite(info.used)) {
            const meter = bar(info.used, info.total, '当前存储容量');
            meter.title = free.title;
            root.append(meter);
        }
        root.append(free);
        if (info.stale) root.append(create('span', '上次采样', 'stale'));
        if (cloud) {
            const usage = create('span', '今日 ↑ ' + resourceBytes(cloud.usage.upload.today) + ' · ↓ ' +
                resourceBytes(cloud.usage.download.today), quotaPressure(cloud) ? 'limit-text' : '');
            usage.title = ['upload', 'download'].map(dir => (dir === 'upload' ? '上传' : '下载') +
                (cloud.policy[dir + '_day_limit'] == null ? '日额度不限' : '日额度剩 ' + resourceBytes(cloud.usage[dir].day_remaining))).join(' · ');
            root.append(usage, button('限额设置', () => editCloudPolicy(cloud.name), 'quota-shortcut'));
            if (focusedQuota) root.querySelector('.quota-shortcut').focus({preventScroll: true});
        }
    }

    function setRailOpen(open) {
        ui('view').classList.toggle('rail-closed', !open);
        ui('rail').inert = !open;
        ui('collapseRail').setAttribute('aria-expanded', String(open));
    }

    function renderRail() {
        const rail = ui('rail');
        const scroll = rail.scrollTop;
        rail.replaceChildren();
        function heading(label, refresh = false) {
            const head = create('div', label, 'rail-heading');
            if (refresh) {
                const control = iconButton('refresh', '刷新存储位置', () => { loadSources(true); refreshCloud(true); });
                control.disabled = loadingSources;
                head.append(control);
            }
            rail.append(head);
        }
        function nav(source, path, label, image, child = false, hint = '', expand = false) {
            const location = source.object_storage ? defaultLocation(source) : {...defaultLocation(source), path};
            const row = button('', () => {
                if (window.matchMedia('(max-width: 700px)').matches) setRailOpen(false);
                navigate(active, location);
            }, 'navrow');
            row.classList.toggle('child', child);
            row.dataset.source = location.source;
            row.dataset.path = location.path;
            row.classList.toggle('offline', source.status === 'offline');
            row.title = label + (path ? ' · ' + path : '');
            hintWarm(row, location);
            if (expand) {
                // The disclosure is independently keyboard accessible; the adjacent button navigates.
                const group = create('div', '', 'storage-source-group');
                const rootsOpen = !collapsedRoots.has(source.id);
                const toggle = iconButton(rootsOpen ? 'down' : 'chev', rootsOpen ? '折叠磁盘' : '展开磁盘', () => {
                    if (rootsOpen) collapsedRoots.add(source.id);
                    else collapsedRoots.delete(source.id);
                    renderRail();
                });
                toggle.setAttribute('aria-expanded', String(rootsOpen));
                group.append(toggle, row);
                rail.append(group);
            } else rail.append(row);
            const info=(child||source.kind==='remote')?capacityInfo(source,path,true):null;
            if(info){row.classList.add('capacity-row');row.append(glyph(image),railCapacity(info,label));return;}
            row.append(glyph(image), create('span', label, 'nlabel'));
            if (hint) {
                if (['online', 'offline'].includes(source.status)) row.append(create('i', '', 'dot' + (source.status === 'offline' ? ' off' : '')));
                row.append(create('span', hint, 'hint'));
            }
        }
        heading('快速访问');
        for (const source of sources) {
            for (const shortcut of source.shortcuts || []) {
                const image = {home: 'home', desktop: 'desktop', downloads: 'download'}[shortcut.id] || 'folder';
                nav(source, shortcut.path, shortcut.name, image);
            }
        }
        rail.append(create('div', '', 'navdivider'));
        heading('设备与磁盘卷', true);
        for (const source of sources.filter(item => item.kind !== 'remote')) {
            const roots = source.object_storage ? [] : source.roots || [];
            if(!initializedRoots && source.kind==='peer' && active?.location.source!==source.id)collapsedRoots.add(source.id);
            nav(source, source.path, source.name, 'computer', false,
                source.kind === 'local' ? '当前设备' : statusLabels[source.status], roots.length > 0);
            if (!collapsedRoots.has(source.id)) for (const path of roots) {const v=exactVolume(source,path);nav(source,path,v?volumeLabel(v):path,'drive',true);}
        }
        rail.append(create('div', '', 'navdivider'));
        if(sources.some(s=>s.kind!=='remote'))initializedRoots=true;
        heading('云存储 (Rclone)');
        const cloudOwners=new Map();
        for(const source of sources.filter(item => item.kind==='remote')){
            const key=source.owner_device||'local';
            if(!cloudOwners.has(key))cloudOwners.set(key,[]);
            cloudOwners.get(key).push(source);
        }
        for(const [key,items] of cloudOwners){
            if(cloudOwners.size>1)heading(key==='local'?'本机云盘':items[0].owner_name||items[0].name);
            for(const source of items)
                nav(source,source.path,source.remote_name||source.name,'cloud',cloudOwners.size>1,statusLabels[source.status]);
        }
        highlightRail();
        rail.scrollTop = scroll;
    }

    // Metadata and disclosure changes rebuild the rail. Browsing only moves the selection.
    function highlightRail() {
        const location = active?.location;
        for (const row of ui('rail').querySelectorAll('.navrow')) {
            const selected = !!location && !location.native_path && row.dataset.source === location.source && row.dataset.path === location.path;
            row.classList.toggle('selected', selected);
            if (selected) row.setAttribute('aria-current', 'location');
            else row.removeAttribute('aria-current');
        }
    }

    function select(pane, entry) {
        focusPane(pane);
        pane.selected = entry;
        drawSelection(pane);
        toolbar();
        if (entry.path_error) notify(entry.path_error, 'warn');
    }

    // Cached native-path previews contain canonical display paths, not native
    // paths. Do not navigate using them before the server resolves the input.
    const derivedNavigation = pane => !pane.location.native_path && validLocation(pane.location);

    function openEntry(pane, entry) {
        if (entry.directory && !entry.path_error) {
            if (derivedNavigation(pane)) {
                if (entry.object) {
                    if (pane.nativeParents.size > 128) pane.nativeParents.delete(pane.nativeParents.keys().next().value);
                    pane.nativeParents.set(JSON.stringify(entry.object), {...pane.location});
                    if (pane.nativeNames.size > 128) pane.nativeNames.delete(pane.nativeNames.keys().next().value);
                    pane.nativeNames.set(JSON.stringify(entry.object), entry.name);
                }
                navigate(pane, entryLocation(pane, entry));
            }
        }
        else select(pane, entry);
    }

    function editAddress(pane) {
        if (findSource(pane)?.object_storage) return;
        const {address} = pane.dom;
        if (address.querySelector('input')) return;
        const input = create('input');
        input.setAttribute('aria-label', '输入目录路径');
        input.spellcheck = false;
        input.value = pane.location.path;
        address.replaceChildren(glyph(sourceIcon(findSource(pane))), input);
        input.addEventListener('keydown', event => {
            if (event.key === 'Enter') {
                event.preventDefault();
                navigate(pane, {...pane.location, path: input.value});
            } else if (event.key === 'Escape') {
                event.stopPropagation();
                input.blur();
            }
        });
        input.addEventListener('blur', () => { if (pane.dom?.address === address) drawAddress(pane); });
        input.focus();
        input.select();
    }

    function drawAddress(pane) {
        const {address} = pane.dom;
        const source = findSource(pane);
        const crumbs = create('div', '', 'crumbs');
        if (source) crumbs.append(button(source.name, () => navigate(pane, defaultLocation(source)), 'crumb'));
        for (const crumb of pane.result?.breadcrumbs || []) {
            if (crumb.name === source?.name && crumb.path === source.path) continue;
            const control = button(crumb.name, () => {
                if (derivedNavigation(pane)) navigate(pane, {...pane.location, path: crumb.path});
            }, 'crumb');
            control.disabled = !derivedNavigation(pane);
            crumbs.append(icon('chev'), control);
        }
        if (!pane.result && pane.location.path) crumbs.append(create('span', pane.location.path, 'crumb'));
        if (pane.location.object) crumbs.append(icon('chev'), create('span', title(pane), 'crumb'));
        address.replaceChildren(glyph(sourceIcon(source)), crumbs,
            ...(source?.object_storage ? [] : [iconButton('edit', '编辑路径', () => editAddress(pane), 'edit')]));
        crumbs.scrollLeft = crumbs.scrollWidth;
    }

    function buildPane(pane, side) {
        const section = create('section', '', 'pane' + (secondary ? ' split' : ''));
        section.setAttribute('aria-label', !secondary ? '文件列表' : side === 0 ? '左侧文件栏' : '右侧文件栏');
        section.addEventListener('pointerdown', () => focusPane(pane));
        section.addEventListener('focusin', () => focusPane(pane));
        const nav = create('div', '', 'navline');
        if (secondary) {
            const sideBadge = create('span', side === 0 ? '左栏' : '右栏', 'pane-side');
            nav.append(sideBadge);
        }
        const controls = create('div', '', 'navcontrols');
        const back = iconButton('back', '后退', () => step(pane, -1));
        const forward = iconButton('forward', '前进', () => step(pane, 1));
        const up = iconButton('up', '上一级', () => {
            if (pane.result && derivedNavigation(pane) && parentLocation(pane)) navigate(pane, parentLocation(pane));
        });
        back.disabled = pane.index === 0;
        forward.hidden = forward.disabled = pane.index === pane.history.length - 1;
        controls.append(back, forward, up, iconButton('refresh', '刷新目录', () => { resetPage(pane); browse(pane, true); }));
        const address = create('div', '', 'address');
        address.addEventListener('dblclick', event => { if (!event.target.closest('button,input')) editAddress(pane); });
        const search = create('label', '', 'searchbox');
        const input = create('input');
        input.setAttribute('aria-label', '搜索当前目录');
        input.type = 'search';
        input.value = pane.query;
        input.addEventListener('input', () => {
            pane.query = input.value;
            resetPage(pane);
            // Invalidate the previous query immediately, including the debounce interval.
            pane.request++;
            pane.loading = true;
            clearTimeout(pane.timer);
            updatePane(pane);
            pane.timer = setTimeout(() => browse(pane), 220);
        });
        search.append(icon('search'), input);
        nav.append(controls, address, search);
        const capacity = create('div', '', 'current-volume');
        const area = create('div', '', 'filearea');
        area.addEventListener('click', event => {
            if (!event.target.closest('.filerow,.filecard,button')) clearSelection(pane);
        });
        const status = create('div', '', 'panel-status');
        section.append(nav, capacity, area, status);
        pane.dom = {section, address, input, area, status, up, capacity};
        return section;
    }

    function mountPanes() {
        const container = ui('panes');
        for (const pane of tabs) if (pane !== primary) pane.dom = null;
        container.classList.toggle('split', !!secondary);
        container.replaceChildren(...[primary, secondary].filter(Boolean).map(buildPane));
        for (const pane of [primary, secondary].filter(Boolean)) drawPane(pane);
        renderTabs();
        renderRail();
        toolbar();
    }

    function setSort(pane, sort, order) {
        if (!pane) return;
        pane.order = order || (pane.sort === sort && pane.order === 'asc' ? 'desc' : 'asc');
        pane.sort = sort;
        resetPage(pane);
        browse(pane);
    }

    function setView(view) {
        if (!active) return;
        active.view = view;
        drawFiles(active);
        drawSelection(active);
        toolbar();
    }

    function pageControl(pane) {
        const controls = create('div', '', 'storage-pagination');
        if (pane.cursors.length > 1) {
            const previous = button('上一页', () => {
                if (derivedNavigation(pane)) { pane.cursors.pop(); browse(pane); }
            });
            previous.disabled = !derivedNavigation(pane);
            controls.append(previous);
        }
        controls.append(create('span', '第 ' + pane.cursors.length + ' 页'));
        if (pane.result?.next != null) {
            const next = button('下一页', () => {
                if (derivedNavigation(pane)) { pane.cursors.push(pane.result.next); browse(pane); }
            });
            next.disabled = !derivedNavigation(pane);
            controls.append(next);
        }
        return controls;
    }

    function drawFiles(pane) {
        const {area} = pane.dom;
        area.replaceChildren();
        if (pane.result?.object_storage && !pane.location.object && !pane.query &&
            !pane.error && findSource(pane)?.platform === 'android') {
            const shared = pane.result.entries.some(row => row.system_directory && row.enabled && row.granted);
            area.append(create('div', shared
                ? '仅显示手机已开放的目录。可在手机「织域 → 存储 → 开放目录」管理授权。'
                : '想访问手机里的其他文件？在手机「织域 → 存储」点「向织域开放手机文件夹」，选好后在这里刷新。', 'phone-folders'));
        }
        if (!pane.result?.entries.length) {
            const box = create('div', '', 'empty');
            const message = pane.loading ? '正在读取目录…' : pane.error || (pane.query ? '没有匹配的项目' : '此文件夹为空');
            box.append(icon(pane.error ? 'offline' : pane.query ? 'search' : 'empty'), create('span', message));
            if (pane.error) box.append(button('重新读取', () => browse(pane)));
            area.append(box);
        } else {
            const detailed = pane.view === 'list';
            const list = create('div', '', detailed ? 'filetable' : 'filegrid');
            if (detailed) {
                const head = create('div', '', 'table-head');
                for (const field of Object.keys(columns)) {
                    const control = button(columns[field], () => setSort(pane, field));
                    control.className = 'col-' + field;
                    if (pane.sort === field) control.append(icon(pane.order === 'asc' ? 'up' : 'down'));
                    head.append(control);
                }
                list.append(head);
            }
            const rows = create('div');
            rows.setAttribute('role', 'listbox');
            rows.setAttribute('aria-label', '文件和文件夹');
            // Let the file cards participate in their parent's grid.
            if (!detailed) rows.className = 'grid-rows';
            for (const entry of pane.result.entries) {
                const [image, kind] = fileKind(entry);
                const row = create('div', '', detailed ? 'filerow' : 'filecard');
                row.tabIndex = 0;
                row.dataset.path = entry.path || JSON.stringify(entry.object || null);
                row.setAttribute('role', 'option');
                row.title = entry.path_error || entry.name + (entry.modified ? '\n修改时间 ' + entry.modified : '');
                const name = create('span', entry.name, 'name');
                if (detailed) {
                    const file = create('span', '', 'filename');
                    file.append(glyph(image), name);
                    row.append(file, create('span', kind, 'type'), create('span', entry.directory ? '—' : bytes(entry.size), 'size'),
                        create('span', entry.modified || '—', 'modified'));
                } else row.append(glyph(image), name, create('small', entry.directory ? kind : bytes(entry.size)));
                row.addEventListener('click', () => select(pane, entry));
                row.addEventListener('dblclick', () => openEntry(pane, entry));
                if (entry.directory && !entry.path_error && derivedNavigation(pane))
                    hintWarm(row, entryLocation(pane, entry));
                row.addEventListener('keydown', event => {
                    if (event.key === 'Enter' || event.key === ' ') {
                        event.preventDefault();
                        if (event.key === 'Enter') openEntry(pane, entry);
                        else select(pane, entry);
                    }
                });
                row.addEventListener('contextmenu', event => {
                    event.preventDefault();
                    select(pane, entry);
                    menu(row, [
                        {icon: 'folder', text: '打开', disabled: !entry.directory || !!entry.path_error || !derivedNavigation(pane), run: () => openEntry(pane, entry)},
                        {icon: 'copy', text: '复制', disabled: !!entry.path_error || !ready(pane), run: copySelection},
                        {icon: 'arrow', text: '复制到另一栏', disabled: !!entry.path_error || !ready(pane) || !copyDestination(other()) || busy(pane.location,other()?.location), run: directCopy},
                        ...(canChooseExecutor(selectedPayload(),other())?[{icon:'computer',text:'指定执行节点并复制',disabled:copying||awaitingStatus(),run:()=>chooseExecutor(row,selectedPayload(),other(),{left:event.clientX,top:event.clientY})}]:[])
                    ], {left: event.clientX, top: event.clientY});
                });
                rows.append(row);
            }
            list.append(rows);
            area.append(list);
        }
        if (pane.result && (pane.result.next != null || pane.cursors.length > 1)) area.append(pageControl(pane));
        area.scrollTop = 0;
    }

    function drawSelection(pane) {
        const dom = pane.dom;
        if (!dom) return;
        dom.section.classList.toggle('active', pane === active);
        for (const [index, row] of dom.area.querySelectorAll('[data-path]').entries()) {
            const selected = pane.selected === pane.result?.entries[index];
            row.classList.toggle('selected', selected);
            row.setAttribute('aria-selected', String(selected));
        }
        const result = pane.result;
        const count = result ? (pane.query ? result.matched + ' / ' : '') + result.total + ' 个项目' : '';
        const status = pane.error ? (result ? ' · 上次结果，刷新失败：' : '读取失败：') + pane.error
            : pane.loading ? (result ? ' · 正在刷新（上次结果）' : '正在读取…') : '';
        dom.status.replaceChildren(create('span', count + status));
        dom.status.title = count + status;
        if (pane.selected) dom.status.append(create('span', '', 'selection-divider'),
            create('span', '已选择 1 项' + (pane.selected.directory ? '' : ' · ' + bytes(pane.selected.size)), 'sel'));
    }

    function drawPane(pane) {
        const dom = pane.dom;
        if (!dom) return;
        dom.up.disabled = !pane.result || !derivedNavigation(pane) || !parentLocation(pane);
        dom.input.placeholder = '筛选…';
        dom.input.title = '筛选 ' + title(pane);
        if (!dom.address.querySelector('input')) drawAddress(pane);
        drawCapacity(pane);
        drawFiles(pane);
        drawSelection(pane);
    }

    function updatePane(pane) {
        drawPane(pane);
        renderTabs();
        highlightRail();
        toolbar();
    }

    function menu(anchor, items, position) {
        const popup = ui('menu');
        popup.replaceChildren();
        for (const item of items) {
            if (!item) { popup.append(create('hr')); continue; }
            const control = button('', () => { closeMenu(); item.run(); });
            control.setAttribute('role', 'menuitem');
            control.disabled = !!item.disabled;
            control.append(icon(item.icon), create('span', item.text));
            if (item.checked) {
                const tick = create('span', '', 'check');
                tick.append(icon('check'));
                control.append(tick);
            }
            popup.append(control);
        }
        const rect = anchor.getBoundingClientRect();
        popup.classList.add('open');
        popup.style.left = Math.max(4, Math.min(position?.left ?? rect.left, innerWidth - popup.offsetWidth - 5)) + 'px';
        popup.style.top = Math.max(4, Math.min(position?.top ?? rect.bottom + 5, innerHeight - popup.offsetHeight - 5)) + 'px';
        popup.querySelector('button:not(:disabled)')?.focus();
    }

    function closeMenu() { ui('menu').classList.remove('open'); }

    function sortMenu() {
        if (!active) return;
        const pane = active;
        const fields = Object.entries(columns).map(([key, text]) => ({icon: 'sort', text,
            checked: pane.sort === key, run: () => setSort(pane, key, pane.order)}));
        menu(ui('sortBtn'), [...fields, null,
            {icon: 'up', text: '升序', checked: pane.order === 'asc', run: () => setSort(pane, pane.sort, 'asc')},
            {icon: 'down', text: '降序', checked: pane.order === 'desc', run: () => setSort(pane, pane.sort, 'desc')}]);
    }

    function toolbar() {
        const canCopy = ready(active) && active.selected && !active.selected.path_error;
        ui('copyBtn').disabled = !canCopy;
        ui('pasteBtn').disabled = !clipboard || !validLocation(clipboard.source) || !copyDestination(active) || busy(clipboard?.source,active?.location);
        ui('crossCopy').hidden = !secondary || !active?.selected;
        const toLeft = active === secondary;
        ui('crossCopy').classList.toggle('to-left', toLeft);
        setLabel(ui('crossCopy'), 'arrow', toLeft ? '复制到左栏' : '复制到右栏');
        ui('crossCopy').disabled = !canCopy || !copyDestination(other()) || busy(active?.location,other()?.location);
        ui('sortBtn').disabled = !active;
        ui('viewBtn').disabled = !active;
        ui('splitBtn').disabled = !primary;
        setLabel(ui('viewBtn'), active?.view === 'grid' ? 'list' : 'grid', active?.view === 'grid' ? '详细信息' : '图标视图');
        setLabel(ui('splitBtn'), 'split', '双栏分屏');
        for (const [id, toggled] of [['splitBtn', !!secondary], ['transferBtn', drawerOpen],
            ['transferFooter', drawerOpen]]) {
            ui(id).classList.toggle('active', toggled);
            ui(id).setAttribute('aria-pressed', String(!!toggled));
        }
        const clip = ui('clipboard');
        clip.hidden = !clipboard;
        if (clipboard !== renderedClipboard) {
            renderedClipboard = clipboard;
            clip.replaceChildren(...(clipboard ? [icon('copy'), create('span', '已复制：' + clipboard.name),
                iconButton('x', '清空复制选择', () => { clipboard = null; toolbar(); })] : []));
        }
        const running = runningCount;
        const transfer = ui('transferBtn');
        transfer.setAttribute('aria-expanded', String(drawerOpen));
        const count = ui('runningCount');
        if (count) {
            count.hidden = running === 0;
            setText(count, running);
        }
        setLabel(ui('transferFooter'), 'transfer', running ? '传输 · ' + running + ' 项进行中' : '传输');
        const service = loadingSources ? '正在读取存储位置…' : available ? '存储服务可用' : '存储服务不可用';
        const serviceStamp = available + ':' + service;
        if (renderedService !== serviceStamp) {
            renderedService = serviceStamp;
            ui('service').replaceChildren(create('i', '', 'dot' + (!available ? ' off' : '')), document.createTextNode(service));
        }
    }

    function selectedPayload() {
        if (!ready(active) || !active.selected || active.selected.path_error) return null;
        const {name, directory} = active.selected;
        return {name, directory, source: entryLocation(active, active.selected)};
    }

    function copySelection() {
        const item = selectedPayload();
        if (!item) return;
        clipboard = item;
        toolbar();
        notify('已复制 ' + item.name + '，可在目标目录粘贴。');
    }

    async function startCopy(item, pane, execution = {}) {
        if (!item || !validLocation(item.source) || !copyDestination(pane) || busy(item.source,pane?.location,execution.executor_device)) return;
        const destination = {...pane.location};
        copying = true;
        ++statusRequest;
        toolbar();
        try {
            const result = await api({action: 'storage-copy', source: item.source, destination, directory: item.directory, ...execution});
            invalidateDestination(destination, {});
            const key=jobKey(result);
            submittedJobs.set(key, destination);
            drawerOpen = true;
            drawDrawer();
            notify(result.dispatch_phase === 'unknown' || result.dispatch_phase === 'pending' ? '派单回执待确认：' + item.name : result.dispatch_phase === 'rejected' ? (result.dispatch_error || '远端未接收任务') : '已开始复制 ' + item.name);
            if (jobs.has(key) && jobs.get(key).phase !== 'running') receiveStatus({jobs: [...jobs.values()]});
        } catch (error) {
            notify(error.message, 'danger');
        } finally {
            copying = false;
            toolbar();
            refreshStatus();
        }
    }

    function directCopy() { return startCopy(selectedPayload(), other()); }
    function canChooseExecutor(item,pane) {
        if(!snapshot?.local?.capabilities?.includes('storage.explicit-dispatch.v1')||!item||!copyDestination(pane)||!validLocation(item.source))return false;
        if (item.source.object || pane.location.object || [item.source.source, pane.location.source]
            .some(id => sources.find(source => source.id === id)?.object_storage)) return false;
        return [item.source.source,pane.location.source].every(id=>id==='local'||id.startsWith('peer/'));
    }
    function chooseExecutor(anchor,item,pane,position) {
        if(!canChooseExecutor(item,pane))return;
        const targets=[{id:'local',name:'当前节点'}];
        for(const peer of snapshot.peers||[]){
            const info=peer.result?.node||peer.last_node;
            const source=sources.find(s=>s.id==='peer/'+peer.endpoint);
            if(source?.connection&&source.status!=='offline'&&info?.capabilities?.includes('storage.explicit-dispatch.v1'))
                targets.push({id:peer.endpoint,name:source.name,connection:source.connection});
        }
        menu(anchor,targets.map(target=>({icon:'computer',text:'由 '+target.name+' 执行',
            disabled:busy(item.source,pane.location,target.id),
            run:()=>startCopy(item,pane,{executor_device:target.id,...(target.connection?{executor_connection:target.connection}:{})})})),position);
    }

    function toggleDrawer() {
        drawerOpen = !drawerOpen;
        if (!drawerOpen && ui('transferDrawer').contains(document.activeElement)) ui('transferBtn').focus();
        drawDrawer();
        toolbar();
        if (drawerOpen && Date.now() >= nextStatus) refreshStatus();
    }

    async function cancelJob(job) {
        const key=jobKey(job);
        if (cancelling.has(key)) return;
        cancelling.add(key);
        drawDrawer();
        try {
            await api({action: 'storage-cancel', ...jobRequest(job)});
            notify('已请求取消复制。');
            await refreshStatus();
        } catch (error) { notify(error.message, 'danger'); }
        finally { cancelling.delete(key); drawDrawer(); }
    }

    async function loadDetails(job, offset = 0) {
        const request = {job, key:jobKey(job), offset, loading: true};
        detail = request;
        drawDrawer();
        try {
            const data = await api({action: 'storage-results', ...jobRequest(job), offset});
            if (detail !== request) return;
            Object.assign(request, data);
        } catch (error) {
            if (detail === request) request.error = error.message;
        } finally {
            request.loading = false;
            if (detail === request) drawDrawer();
        }
    }

    function drawDetails() {
        const box = create('div', '', 'jobdetail');
        if (detail.loading) box.textContent = '正在读取文件明细…';
        else if (detail.error) {
            box.append(create('span', detail.error), button('重试', () => loadDetails(detail.job, detail.offset)));
        } else {
            for (const item of detail.entries) box.append(create('div', item.name + ' · ' + item.message));
            if (!detail.entries.length) box.append(create('span', '暂无文件记录。'));
            if (detail.offset) box.append(button('返回首页', () => loadDetails(detail.job)));
            if (detail.next != null) box.append(button('下一页', () => loadDetails(detail.job, detail.next)));
        }
        return box;
    }

    function locationLabel(location) {
        if (!location) return '';
        const name = location.name || sources.find(source => source.id === location.source)?.name || location.source;
        return name + ' · ' + (location.path || '/');
    }

    function makeJobRow(job) {
        const root = create('div', '', 'job');
        const name = create('span'), phase = create('span');
        const head = create('div', '', 'jobtop');
        head.append(glyph(job.directory ? 'folder' : 'file'), name, phase);
        const path = create('div', '', 'jobpath');
        const source = create('div'), destination = create('div');
        path.append(source, destination);
        const track = create('div', '', 'progress'), fill = create('div');
        track.append(fill);
        const actions = create('div', '', 'jobactions'), controls = create('div'), message = create('span');
        const cancel = button('取消', () => cancelJob(job));
        const expand = button('文件明细', () => {
            if (detail?.key === jobKey(job)) { detail = null; drawDrawer(); }
            else loadDetails(job);
        });
        controls.append(cancel, expand);
        actions.append(message, controls);
        const details = create('div');
        root.append(head, path, track, actions, details);
        return {root, name, phase, source, destination, track, fill, message, cancel, expand, details};
    }

    function drawDrawer() {
        const drawer = ui('transferDrawer');
        drawer.classList.toggle('open', drawerOpen);
        drawer.inert = !drawerOpen;
        if (!drawerOpen) return;
        if (!drawerDom) {
            const header = create('div', '', 'drawerhead'), slots = create('span', '', 'slot-badge');
            const close = iconButton('x', '关闭传输记录', toggleDrawer);
            header.append(icon('transfer'), create('strong', '传输记录'), slots, close);
            const list = create('div', '', 'transferlist'), notices = create('div');
            const error = create('p', '', 'error'), retry = button('重试', refreshStatus);
            const empty = create('p', '暂无传输记录。', 'quiet');
            notices.append(error, retry, empty);
            list.append(notices);
            drawer.replaceChildren(header, list);
            drawerDom = {list, slots, close, error, retry, empty};
        }
        const {list, slots, close, error, retry, empty} = drawerDom;
        const scroll = list.scrollTop, focused = drawer.contains(document.activeElement) ? document.activeElement : null;
        setText(slots, '本机并行槽位 ' + localRunningCount + ' / 2');
        setText(error, statusError);
        error.hidden = retry.hidden = !statusError;
        empty.hidden = Boolean(statusError || jobs.size);
        for (const [id, row] of drawerRows) if (!jobs.has(id)) { row.root.remove(); drawerRows.delete(id); }
        let index = 1;
        for (const [key, job] of jobs) {
            let row = drawerRows.get(key);
            if (!row) { row = makeJobRow(job); drawerRows.set(key, row); }
            // Progress frames update existing nodes; action focus and expanded
            // file results must survive while bytes and speed change.
            if (list.children[index] !== row.root) list.insertBefore(row.root, list.children[index] || null);
            index++;
            const phase = job.phase;
            const recovering = phase === 'running' && job.lifecycle === 'recovering';
            const unknown = phase === 'running' && job.lifecycle === 'unknown';
            const label = recovering ? '正在核实写入进程' : unknown ? '写入状态未知'
                : job.failure?.code === 'conflict' ? '同名冲突' : phaseLabels[phase] || phase;
            setText(row.name, job.name + (job.owner_device ? ' · 执行节点 ' + (job.owner_name || job.owner_device.slice(0, 8)) : ''));
            setText(row.phase, label);
            row.phase.className = 'jobphase ' + phase;
            row.source.hidden = !job.source;
            setText(row.source, locationLabel(job.source));
            // Older journals only recorded the final target path.
            setText(row.destination, '→ ' + (locationLabel(job.destination) || job.target || '—'));
            const message = job.failure?.message || job.error || '';
            let progress = '';
            row.track.hidden = phase !== 'running' || !(job.total > 0);
            if (phase === 'running' && job.total > 0) {
                const percent = Math.max(0, Math.min(100, Math.floor(100 * (job.bytes || 0) / job.total)));
                row.fill.style.width = percent + '%';
                progress = bytes(job.bytes || 0) + ' / ' + bytes(job.total) + ' · ' + percent + '%';
                if (job.stage === 'upload') progress = '发送归档 · ' + progress;
                if (job.stage === 'materialize') progress = '正在目标设备写入文件 · ' + progress;
                if (job.stage === 'segments' && percent === 100) progress = '正在确认最后的分片 · ' + bytes(job.total);
                if (job.stage === 'verify') progress = '接收完成，正在校验 · ' + bytes(job.total);
            } else if (phase === 'running' && job.stage === 'materialize') {
                progress = '正在目标设备写入文件…';
            }
            if (phase === 'running' && Number.isFinite(job.speed)) {
                progress = [progress, bytes(job.speed) + '/s'].filter(Boolean).join(' · ');
            }
            if (job.mode === 'segmented' && phase === 'running') progress = progress ? '并行分片 · ' + progress : '正在接收分片…';
            if (job.mode === 'segmented' && (phase === 'running' || phase === 'complete')
                && Number.isFinite(job.assisted_bytes) && job.assisted_bytes > 0) {
                progress = [progress || message, '成员协作接收 ' + bytes(job.assisted_bytes)].filter(Boolean).join(' · ');
            }
            setText(row.message, unknown ? job.lifecycle_error || '暂时无法确认写入进程状态，请稍后重试。'
                : recovering ? '正在核实写入进程' : progress || message || (phase === 'running' ? '正在传输…' : ''));
            row.cancel.hidden = phase !== 'running';
            row.cancel.disabled = cancelling.has(key);
            const expanded = detail?.key === key ? detail : null;
            setText(row.expand, expanded ? '收起' : '文件明细');
            if (row.detail !== expanded || row.detailLoading !== expanded?.loading) {
                row.detail = expanded;
                row.detailLoading = expanded?.loading;
                row.details.replaceChildren(...(expanded ? [drawDetails()] : []));
            }
            row.details.hidden = !expanded;
            if (focused === row.cancel && row.cancel.hidden) row.expand.focus({preventScroll: true});
        }
        list.scrollTop = scroll;
        if (focused && !focused.isConnected) close.focus({preventScroll: true});
    }

    function invalidateDestination(destination, job) {
        if (!destination || destination.unavailable) return;
        const source = sources.find(item => item.id === destination.source)
            || deviceSnapshot?.find(item => item.id === destination.source);
        const normalize = path => normalizeDiskPath(source, path);
        const folder = normalize(destination.path);
        const target = job.directory && job.target != null ? normalize(job.target) : null;
        const affected = location => {
            if (location.source !== destination.source ||
                (destination.connection && location.connection !== destination.connection)) return false;
            if (destination.object) return !!location.object &&
                JSON.stringify(location.object.owner) === JSON.stringify(destination.object.owner) &&
                location.object.root === destination.object.root;
            const current = normalize(location.path);
            return current === folder || (target !== null &&
                (target === '/' || current === target || current.startsWith(target + '/')));
        };
        const affectedPanes = [...tabs, secondary].filter(pane => pane &&
            (affected(pane.location) || (aliasFor(pane.location) && affected(aliasFor(pane.location)))));
        invalidatePages(affected, location => affected(location) || (location.native_path &&
            location.source === destination.source &&
            (!destination.connection || location.connection === destination.connection)));
        for (const pane of affectedPanes) {
            resetPage(pane);
            if (visible(pane)) browse(pane);
            else {
                ++pane.request;
                clearTimeout(pane.timer);
                pane.timer = null;
                pane.loading = false;
                pane.invalid = true;
            }
        }
    }

    function receiveStatus(data, readback = false) {
        if (!Array.isArray(data?.jobs)) return;
        for (const change of data.directory_changes || []) {
            if (!change.id || seenDirectoryChanges.has(change.id)) continue;
            seenDirectoryChanges.add(change.id);
            while(seenDirectoryChanges.size>128)seenDirectoryChanges.delete(seenDirectoryChanges.values().next().value);
            invalidateDestination(change.destination,change);
        }
        // Index once by complete execution identity. A delayed frame must not
        // revive a finished job, even if another owner is running the same ID.
        const next = new Map();
        for (const job of data.jobs) {
            const key = jobKey(job);
            const old = jobs.get(key);
            next.set(key, job.phase === 'running' && old && old.phase !== 'running' ? old : job);
        }
        if (statusStream && !readback) {
            const expected = [...submittedJobs.keys(), ...readbackIds];
            if (detail) expected.push(detail.key);
            if (expected.some(key => !next.has(key))) {
                // A buffered frame can predate a POST or follow history pruning.
                // Keep the visible transfers and their details until a fresh read resolves it.
                if (!needsStatusRead || Date.now() >= nextStatus) {
                    needsStatusRead = true;
                    refreshStatus();
                }
                return;
            }
            ++statusRequest;
        }
        readbackIds = readback ? [...next.keys()] : [];
        receivedStatus = true;
        const previous = jobs;
        jobs = next;
        const changed = drawerOpen && (statusError || JSON.stringify([...previous.values()]) !== JSON.stringify([...jobs.values()]));
        needsStatusRead = false;
        statusError = '';
        runningCount = localRunningCount = 0;
        for (const [key, job] of jobs) {
            if (job.phase === 'running') {
                runningCount++;
                if (!job.owner_device) localRunningCount++;
                continue;
            }
            const old = previous.get(key);
            if (!submittedJobs.has(key) && old?.phase !== 'running' && !(job.owner_device && !old)) continue;
            invalidateDestination(job.destination || submittedJobs.get(key), job);
            if (detail?.key === key) loadDetails(job, detail.offset);
            if (submittedJobs.has(key)) {
                notify(job.phase === 'complete' ? '复制已完成。' : job.phase === 'cancelled' ? '复制已取消。' :
                    (job.failure?.message || job.error || '复制失败。'), job.phase === 'error' ? 'danger' : job.phase === 'cancelled' ? 'warn' : 'good');
                submittedJobs.delete(key);
            }
        }
        if (readback) {
            // A fresh read after submission can also find that history was pruned
            // while disconnected. A buffered SSE frame can predate the submission.
            for (const [key, old] of previous) {
                if (old.phase !== 'running' || jobs.has(key)) continue;
                invalidateDestination(old.destination || submittedJobs.get(key), old);
                submittedJobs.delete(key);
            }
            for (const [id, destination] of submittedJobs) {
                if (jobs.has(id)) continue;
                invalidateDestination(destination, {directory: true, target: destination.path});
                submittedJobs.delete(id);
            }
        }
        if (detail && !jobs.has(detail.key)) detail = null;
        if (changed) drawDrawer();
        toolbar();
    }

    async function refreshStatus() {
        if (copying || (statusStream && !needsStatusRead && !awaitingStatus())) return;
        const request = ++statusRequest;
        nextStatus = Infinity;
        try {
            const data = await api({action: 'storage-status'});
            if (request !== statusRequest) return;
            receiveStatus(data, true);
        } catch (error) {
            if (request === statusRequest) { statusError = error.message; drawDrawer(); }
        } finally {
            if (request === statusRequest) nextStatus = Date.now() + (needsStatusRead || awaitingStatus() || runningCount ? 1600 : 8000);
        }
    }

    function keyboard(event) {
        if (ui('view').closest('[hidden]') || event.defaultPrevented || document.querySelector('dialog[open]')) return;
        if (event.key === 'Escape') {
            if (ui('menu').classList.contains('open')) closeMenu();
            else if (drawerOpen) toggleDrawer();
            return;
        }
        if (!active || event.target.closest('input,textarea,select,[contenteditable="true"]')) return;
        const key = event.key.toLowerCase();
        const mod = event.ctrlKey || event.metaKey;
        if (mod && key === 'c' && active.selected) copySelection();
        else if (mod && key === 'v' && clipboard) startCopy(clipboard, active);
        else if (mod && key === 't') addTab();
        else if (event.altKey && key === 'arrowleft') step(active, -1);
        else if (event.altKey && key === 'arrowright') step(active, 1);
        else if (event.altKey && key === 'arrowup' && !active.dom.up.disabled) active.dom.up.click();
        else return;
        event.preventDefault();
    }

    function openCloud() { activate(CLOUD); }

    function initialize() {
        ui('newTab').append(icon('plus'));
        setLabel(ui('collapseRail'), 'sidebar', '位置');
        setRailOpen(!window.matchMedia('(max-width: 700px)').matches);
        setLabel(ui('copyBtn'), 'copy', '复制');
        setLabel(ui('pasteBtn'), 'paste', '粘贴');
        setLabel(ui('crossCopy'), 'arrow', '复制到另一栏');
        setLabel(ui('sortBtn'), 'sort', '排序', true);
        setLabel(ui('transferBtn'), 'transfer', '传输记录');
        const count = create('span', '', 'transfer-count');
        count.id = 'storage-runningCount';
        ui('transferBtn').append(count);
        setLabel(ui('cloudBtn'), 'cloud', '云盘管理');
        ui('cloudBtn').addEventListener('click', openCloud);
        const actions = {
            newTab: addTab, collapseRail: () => setRailOpen(ui('rail').inert),
            copyBtn: copySelection, pasteBtn: () => startCopy(clipboard, active),
            crossCopy: directCopy, sortBtn: sortMenu, splitBtn: toggleSplit, transferBtn: toggleDrawer,
            transferFooter: toggleDrawer,
            viewBtn: () => setView(active?.view === 'grid' ? 'list' : 'grid')
        };
        for (const [id, action] of Object.entries(actions)) ui(id).addEventListener('click', action);
        for(const [id,selection,target] of [['pasteBtn',()=>clipboard,()=>active],['crossCopy',selectedPayload,other]]){
            ui(id).addEventListener('contextmenu',event=>{
                if(!canChooseExecutor(selection(),target()))return;
                event.preventDefault();chooseExecutor(ui(id),selection(),target(),{left:event.clientX,top:event.clientY});
            });
        }
        document.addEventListener('pointerdown', event => {
            if (!event.target.closest('#storage-menu,#storage-sortBtn,#storage-viewBtn')) closeMenu();
        });
        document.addEventListener('keydown', keyboard);
        renderTabs();
        toolbar();
        loadSources();
    }

    function openStorageLocation(id,path,connection,nativePath=false){
        const source = sources.find(s=>s.id===id);
        if (!loadedSources || !active || (!source && loadingSources)) {
            pendingLocation = {source:id,path,connection,nativePath};
            return;
        }
        if (!source) { notify('该存储位置当前不可用。','warn'); return; }
        if(connection && source.connection!==connection){notify('此设备连接已变更，请重新选择目录。','warn');return;}
        if (source.object_storage) {
            navigate(active, defaultLocation(source));
            return;
        }
        let target=path;
        if(!nativePath && target!=null && source.kind==='peer' && source.platform==='windows'){
            target=String(target).replace(/\\/g,'/');if(/^[a-z]:/i.test(target))target='/'+target;
        }
        if (source.kind !== 'remote' && collapsedRoots.delete(source.id)) renderRail();
        navigate(active,{...defaultLocation(source),path:target==null?source.path:target,...(nativePath?{native_path:true}:{})});
    }
    return {
        sync: syncDevices,
        receiveStatus,
        async refreshTransferSummary() {
            if (Date.now() >= nextStatus) await refreshStatus();
            return receivedStatus && !statusError ? [...jobs.values()] : null;
        },
        setStatusStream(active) {
            if (statusStream === active) return;
            statusStream = active;
            needsStatusRead = false;
            statusRequest++;
            nextStatus = active ? Infinity : 0;
        },
        openLocation: openStorageLocation,
        projectDirectory,
        hintProjectDirectory(element, location) { hintWarm(element, location, true); },
        folderCreated(parent) { invalidateDestination(parent, {}); },
        setCloudRows(rows) {
            const next = new Map(rows.map(row => [row.name, row]));
            // The rail displays capacity and quota pressure, not transfer speed
            // or seven-day history. Those updates must not disturb its controls.
            const railState = map => [...map].map(([name, cloud]) =>
                [name, cloud.quota, cloud.capacity_stale, quotaPressure(cloud)]);
            const changed = JSON.stringify(railState(cloudMetadata)) !== JSON.stringify(railState(next));
            cloudMetadata = next;
            if (started) {
                // New generations replace old source IDs instead of silently
                // redirecting an open tab/clipboard to a different account.
                if (loadedSources) {
                    const remote = memberClouds(rows);
                    const current = sources.filter(source=>source.id.startsWith('cloud/'));
                    const signature = list => list.map(source=>[source.id,source.name,source.connection,source.status]);
                    if (JSON.stringify(signature(current))!==JSON.stringify(signature(remote)))
                        reconcileSources([...sources.filter(source=>!source.id.startsWith('cloud/')),...remote], available||remote.some(s=>s.status!=='offline'));
                }
                if (changed) renderRail();
                for (const pane of [primary, secondary].filter(Boolean)) drawCapacity(pane);
            }
        },
        show() {
            if (!started) { started = true; initialize(); }
            if (Date.now() >= nextStatus) refreshStatus();
            pumpWarm();
        }
    };
})();

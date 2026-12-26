'use strict';

// 文件页。前半部分管读取、缓存和连接核对，后半部分是界面。布局和操作习惯沿用 Windows 资源管理器。
const storageView = (() => {
    const ui = name => $('storage-' + name);
    const {make, icon, size} = WeviarUI;
    const columns = {name: '名称', modified: '修改日期', type: '类型', size: '大小'};
    // 扩展名对应的图标和类型名。没有列出的写成「XXX 文件」。
    const kinds = new Map();
    for (const [image, label, names] of [
        ['image', '图片', 'png jpg jpeg gif svg webp bmp ico tif tiff heic avif'], ['zip', '压缩文件', 'zip gz tgz 7z tar rar xz zst bz2'],
        ['table', '表格', 'csv tsv xls xlsx ods'], ['text', '文档', 'md txt doc docx pdf rtf odt ppt pptx'], ['text', '日志', 'log'],
        ['file', '视频', 'mp4 mkv mov avi webm'], ['file', '音频', 'mp3 wav flac aac ogg m4a'], ['file', '安装包', 'msi apk deb rpm'], ['file', '程序', 'exe'],
        ['code', '文件', 'py js mjs cjs ts tsx jsx css html json yaml yml toml xml sh ps1 bat rs go java kt c h cpp hpp cs swift rb php sql vue ipynb']
    ]) for (const name of names.split(' ')) kinds.set(name, [image, name.toUpperCase() + ' ' + label]);
    const MANY = 20, PAST = 10;
    const tabs = [];
    let primary, secondary, active, paneCount = 0;
    let sources = [], jobs = new Map(), clipboard = null;
    let runningCount = 0, localRunningCount = 0;
    const submittedJobs = new Map(); // 本页提交的任务 → 目标文件夹和所属的这批复制
    const queue = []; // 还没提交的复制，只在这个页面里有效
    const seenDirectoryChanges = new Set();
    let started = false, available = false, loadingSources = false, copying = false, queueCount = 0;
    const collapsedRoots = new Set();
    let pendingLocation = null, cloudMetadata = new Map();
    let initializedRoots = false;
    let nextStatus = 0, statusRequest = 0, detail = null, statusStream = false;
    let statusError = '', receivedStatus = false, needsStatusRead = false;
    let readbackIds = [];
    const cancelling = new Set();
    let activity = null, drag = null, menuOpener = null, clickedPlace = '';
    let tabStamp = '', railStamp = '', clipStamp = null;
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
    const GONE = '这个位置现在用不了，请在左侧另选一个。';

    const samePath = (a, b) => a && b && a.source === b.source && a.path === b.path && JSON.stringify(a.object || null) === JSON.stringify(b.object || null) && !!a.native_path === !!b.native_path;
    const same = (a, b) => samePath(a, b) && a.connection === b.connection;
    const findSource = pane => sources.find(item => item.id === pane?.location?.source);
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
    // Older nodes also set owner_device on local phone transfers.
    const isDispatch = job => job.task_scope ? job.task_scope === 'remote' :
        Boolean(job.owner_device && (job.mode !== 'native' || job.owner));
    const ownerOf = job => isDispatch(job) ? job.owner : job.task_owner;
    const latestAttempt = (old, job) => {
        if (!old) return job;
        const delta = (job.attempt || 0) - (old.attempt || 0);
        if (delta) return delta > 0 ? job : old;
        if (old.checkpoint_discarded && !job.checkpoint_discarded) return old;
        return job.phase === 'running' && ['complete', 'cancelled', 'error'].includes(old.phase) ? old : job;
    };
    const jobKey = job => {
        const owner=ownerOf(job);
        return JSON.stringify([isDispatch(job)?'remote':'local',owner?.device||(isDispatch(job) && job.owner_device)||'',
            owner?.account||'',owner?.member||'',owner?.incarnation||'',job.id ?? job.job]);
    };
    const jobRequest = job => ({job:job.id,task_scope:isDispatch(job)?'remote':'local',
        ...(ownerOf(job)?{owner:ownerOf(job)}:{}),
        ...(job.mode === 'native' && !isDispatch(job) ? {attempt: job.attempt ?? 0} : {})});
    const awaitingStatus = () => [...submittedJobs.keys()].some(key => !jobs.has(key));
    const busy = (source,destination,executor) => {
        const ids=[source?.source||'',destination?.source||''];
        const remoteCloud=ids.some(id=>id.startsWith('cloud/'));
        const localOnly=ids.some(id=>id.startsWith('remote/'))||(!remoteCloud&&ids[1]==='local')||ids.some(id=>!id);
        // 同一个云盘同时只能进行一项复制。别的设备执行的任务里，remote/ 指的是那台设备自己的云盘。
        const clouds=ids.filter(id=>/^(remote|cloud)\//.test(id));
        if (clouds.length && [...jobs.values()].some(job=>job.phase==='running' && [job.source?.source,job.destination?.source]
            .some(id=>clouds.includes(id) && (!isDispatch(job) || id.startsWith('cloud/'))))) return true;
        return (executor ? executor==='local' : localOnly) && localRunningCount >= 2;
    };
    const entryLocation = (pane, entry) => entry.object
        ? {source:pane.location.source, connection:pane.location.connection, object:entry.object}
        : {...pane.location, path:entry.path, ...(entry.object_id ? {object_id:entry.object_id} : {})};
    const canonicalLocation = (location, result) => result.object_storage ? {...result.location} : {...location, path:result.path};
    const parentLocation = pane => pane.result?.object_storage
        ? (pane.location.object ? pane.nativeParents.get(JSON.stringify(pane.location.object)) || defaultLocation(findSource(pane)) : null)
        : (pane.result && pane.result.parent !== pane.location.path ? {...pane.location, path:pane.result.parent} : null);
    const title = pane => (pane.location.object && pane.nativeNames?.get(JSON.stringify(pane.location.object))) || pane.result?.breadcrumbs?.at(-1)?.name || pane.location.path?.split(/[\\/]/).filter(Boolean).at(-1) || findSource(pane)?.name || '文件夹';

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
                throw new Error('连接已经变化，请重新打开这个文件夹。');
            if ((!result.object_storage && typeof result.path !== 'string') || !Array.isArray(result.entries))
                throw new Error('读到的文件夹内容格式不对。');
            const canonical = canonicalLocation(location, result);
            delete canonical.native_path;
            // Invalidated replies must not become a fresh verification in
            // either view, even when their connection token is still valid.
            if (entry.invalidated || entry.invalidations.some(matches => matches(canonical)))
                throw new Error('文件夹内容有变化，请重新读取。');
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
            if (queuedProject) queuedProject.reject(new Error('已经换了别的文件夹。'));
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
            job.reject(new Error('文件夹或设备连接已经变化。'));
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

    /* 选中项。记的是当前这一页里的序号，重新读取后按身份对应到新的序号。 */
    const picked = pane => !pane?.result ? [] : [...pane.selected].sort((a, b) => a - b).map(i => pane.result.entries[i]);
    const entryKey = entry => JSON.stringify([entry.path ?? null, entry.object_id ?? null, entry.object ?? null, !!entry.directory]);
    // 同名或编码有歧义的条目没有可靠的身份，重新读取后不沿用。
    const pickKeys = pane => picked(pane).filter(entry => !entry.path_error).map(entryKey);
    function findKeys(result, keys) {
        const wanted = new Set(keys), found = new Map();
        if (wanted.size) result.entries.forEach((entry, i) => {
            const key = entryKey(entry);
            if (wanted.has(key)) found.set(key, found.has(key) || entry.path_error ? -1 : i);
        });
        return new Set([...found.values()].filter(i => i >= 0));
    }
    // A page change has no previous anchor. On refresh, follow the entry
    // itself, even if the directory was reordered while loading.
    function restoreSelection(pane, result, previous) {
        pane.result = result;
        pane.selected = result && previous ? findKeys(result, previous.picks) : new Set();
        const locate = index => {
            const entry = previous?.result?.entries[index];
            return entry && result && !entry.path_error ? findKeys(result, [entryKey(entry)]).values().next().value : undefined;
        };
        pane.mark = locate(pane.mark) ?? pane.selected.values().next().value ?? 0;
        pane.anchor = locate(pane.anchor) ?? pane.mark;
    }
    // 返回上一级时选中刚才那个文件夹，新建后选中新文件夹。
    function applyPick(pane) {
        if (!pane.pick || !pane.result) return;
        const {path, object} = pane.pick, wanted = JSON.stringify(object || null);
        const at = pane.result.entries.findIndex(entry => entry.directory && !entry.path_error &&
            (object ? JSON.stringify(entry.object || null) === wanted : !!path && entry.path === path));
        if (at < 0) return;
        pane.selected = new Set([at]);
        pane.mark = pane.anchor = at;
        pane.pick = null;
        pane.reveal = true;
    }

    function makePane(location) {
        return {id: ++paneCount, location, history: [location], index: 0, view: active?.view || 'list', sort: 'name', order: 'asc',
            query: '', selected: new Set(), mark: 0, anchor: 0, result: null, shown: '', last: null, pick: null, reveal: false, editing: false,
            loading: false, error: '', request: 0, timer: null, cursors: [null], dom: null, invalid: false, inflight: 0, requested: 0,
            disposed: false, refreshLocation: null, nativeParents: new Map(), nativeNames: new Map()};
    }

    function clearSelection(pane) {
        pane.selected = new Set();
        if (visible(pane) && pane.dom) drawSelection(pane);
        toolbar();
    }

    function resetPage(pane) {
        // 重新读取同一页时先留着原来的内容和选中项，读到新的再换。
        if (pane.result) pane.last = {key: pane.shown, result: pane.result, picks: pickKeys(pane)};
        pane.cursors = [null];
        pane.selected = new Set();
        pane.result = null;
        pane.error = '';
    }

    const pageRequest = pane => listingPayload(pane.location, pane.query, pane.sort, pane.order, pane.cursors.at(-1));

    function browse(pane, refresh = false) {
        if (pane.disposed) return;
        if (refresh) pane.refreshLocation = pane.location;
        clearTimeout(pane.timer);
        pane.timer = null;
        pane.invalid = false;
        ++pane.request;
        pane.error = '';
        pane.loading = true;
        const payload = pageRequest(pane), key = listingKey(payload), last = pane.last?.key === key ? pane.last : null;
        const previous = pane.shown === key && pane.result ? {result:pane.result, picks:pickKeys(pane)} : last;
        // Show exactly this page immediately; never display another directory
        // as the new one. Copy/paste stays disabled until the server confirms.
        restoreSelection(pane, cachedPage(payload)?.result || previous?.result || null, previous);
        pane.last = null;
        pane.shown = key;
        applyPick(pane);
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
        const payload = pageRequest(pane);
        pane.refreshLocation = null;
        let unchanged = false;
        try {
            if (!available || !validLocation(location)) throw new Error(GONE);
            const result = await readListing(payload, refresh);
            if (request !== pane.request || pane.disposed) return;
            if (!validLocation(location) || (location.connection && result.connection !== location.connection)) {
                throw new Error('连接已经变化，请重新打开这个文件夹。');
            }
            unchanged = Boolean(pane.result && !location.native_path && (result.object_storage || location.path === result.path) &&
                JSON.stringify(pane.result) === JSON.stringify(result));
            if (!unchanged) {
                restoreSelection(pane, result, pane.result && {result:pane.result, picks:pickKeys(pane)});
            }
            pane.location = canonicalLocation(location, result);
            delete pane.location.native_path;
            pane.history[pane.index] = pane.location;
            pane.shown = listingKey(pageRequest(pane));
            applyPick(pane);
            pane.pick = null;
            if (pane === active) syncTrail(true);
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
                if (visible(pane)) updatePane(pane);
            }
            pumpBrowses();
        }
    }

    // 地址里写设备编号或云盘，后面是路径。手机的文件夹没有固定路径，只写到设备。
    function syncTrail(replace = false) {
        if (!active || pendingLocation) return;
        const {source, path, native_path} = active.location;
        trail(STORAGE, [source.startsWith('peer/') ? source.slice(5) : source, ...(path && !native_path ? [path] : [])], replace);
    }

    function navigate(pane, location, record = true, replace = false) {
        if (!pane || !location) return;
        pendingLocation = null;
        const from = pane.location;
        if (record && !same(location, from)) {
            pane.history.splice(pane.index + 1, Infinity, location);
            pane.index = pane.history.length - 1;
        }
        pane.location = location;
        pane.query = '';
        pane.editing = false;
        resetPage(pane);
        pane.mark = pane.anchor = 0;
        pane.pick = from.source === location.source && !same(from, location) ? from : null;
        browse(pane);
        if (pane === active) syncTrail(replace);
    }

    function step(pane, offset, replace = false) {
        const index = pane.index + offset;
        if (index < 0 || index >= pane.history.length) return;
        pane.index = index;
        navigate(pane, pane.history[index], false, replace);
    }

    function goUp(pane) {
        if (pane.result && derivedNavigation(pane) && parentLocation(pane)) navigate(pane, parentLocation(pane));
    }

    function reload(pane) {
        resetPage(pane);
        browse(pane, true);
    }

    function addTab(location = active?.location) {
        if (!location) return;
        primary = makePane({...location});
        tabs.push(primary);
        active = primary;
        mountPanes();
        browse(primary);
        syncTrail();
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
        syncTrail(true);
    }

    function toggleSplit() {
        if (!primary) return;
        if (secondary) {
            discard(secondary);
            secondary = null;
            active = primary;
            mountPanes();
            syncTrail(true);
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
        syncTrail(true);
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
        if (clipboard && (!available || !validLocation(clipboard.from))) clipboard = null;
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
                pane.editing = false;
            }
            if (!(reload || changed || availabilityChanged || Boolean(old) !== Boolean(source))) continue;
            pane.request++;
            clearTimeout(pane.timer);
            pane.timer = null;
            resetPage(pane);
            pane.loading = false;
            pane.invalid = available && validLocation(pane.location);
            if (!pane.invalid) pane.error = GONE;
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
                drawAddress(pane);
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
            alertText(data.warning || (!usable ? '本机还没有 Rclone，装好以后重新读取。' : ''));
            reconcileSources(next, usable, refresh && loadedSources);
            loadedSources = true;
        } catch (error) {
            alertText(controller.signal.aborted ? '读取位置超时。' : error.message);
        } finally {
            clearTimeout(timeout);
            loadingSources = false;
            showPendingLocation();
            renderRail();
            toolbar();
        }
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

    /* 位置的名称和路径 */
    const sourceOf = location => sources.find(source => source.id === location?.source);
    const isCloud = source => source?.kind === 'remote';
    const ownerId = source => !source || source.id === 'local' ? LOCAL : isCloud(source) ? source.owner_device || LOCAL : source.id.slice(5);
    const tint = source => WeviarUI.thread(colorKey(ownerId(source)));
    // Windows 设备的路径在协议里写成 /C:/x。给人看和复制时换回 C:\x，输入时再换过去。
    function pathText(location) {
        const source = sourceOf(location), path = location?.path || '';
        if (isCloud(source) || source?.id === 'local' || source?.platform !== 'windows') return path;
        return path.replace(/^\/(?=[a-z]:)/i, '').replace(/\//g, '\\').replace(/^([a-z]:)$/i, '$1\\');
    }
    function wirePath(source, text) {
        if (source?.kind !== 'peer' || source.platform !== 'windows') return text;
        const path = String(text).replace(/\\/g, '/');
        return /^[a-z]:/i.test(path) ? '/' + path : path;
    }
    function placeText(pane) {
        const source = findSource(pane), path = pane.location.object ? title(pane) : pathText(pane.location);
        return (source?.name || pane.location.source) + (path ? ' 的 ' + path : '');
    }
    // 根目录的标签写成「设备 C:」，其余写文件夹名。
    function tabName(pane) {
        const source = findSource(pane), name = title(pane), root = !pane.location.object && /^(|[\\/]+|[\\/]?[a-z]:[\\/]?)$/i.test(pane.location.path || '');
        const drive = root ? pathText(pane.location).replace(/[\\/]+$/, '') : '';
        return !root ? name : [source?.name || name, drive].filter(Boolean).join(' ');
    }
    function alertText(message) {
        put(ui('error'), message || '');
        ui('alert').hidden = !message;
    }
    function put(node, value) {
        const text = String(value);
        if (node.textContent !== text) node.textContent = text;
    }
    const notify = (message, tone = 'good') => WeviarUI.toast(message, tone);
    const plain = (name, label, run, className) => {
        const node = make('button', className, icon(name));
        node.type = 'button';
        node.title = label;
        node.setAttribute('aria-label', label);
        node.addEventListener('click', run);
        return node;
    };
    const textButton = (label, run, className = 'btn') => button(label, run, className);

    /* 标签页 */
    function renderTabs() {
        const rows = tabs.map(pane => [pane.id, tabName(pane), placeText(pane), pane === primary, ownerId(findSource(pane))]);
        const stamp = JSON.stringify(rows), host = ui('tabs');
        ui('newTab').disabled = !active;
        if (stamp === tabStamp) return;
        tabStamp = stamp;
        const held = host.contains(document.activeElement) ? document.activeElement.closest('.fx-tab').dataset.tab : '';
        host.replaceChildren(...tabs.map((pane, i) => {
            const [id, name, place, current] = rows[i];
            const label = button('', () => switchTab(pane));
            label.append(tint(findSource(pane)), make('span', 'cut', name));
            label.title = place;
            setCurrent(label, current);
            const tab = make('div', 'fx-tab', label, tabs.length > 1 && plain('x', '关闭 ' + name, () => closeTab(pane), 'fx-x'));
            tab.dataset.tab = id;
            tab.toggleAttribute('data-on', current);
            tab.addEventListener('auxclick', event => { if (event.button === 1) { event.preventDefault(); closeTab(pane); } });
            return tab;
        }));
        if (held) host.querySelector('[data-tab="' + held + '"] button')?.focus({preventScroll: true});
    }

    /* 位置树：快速访问、设备和磁盘、云盘 */
    function volumeLabel(source, volume, path) {
        const drive = /^[\\/]?([a-z]:)[\\/]?$/i.exec(path)?.[1];
        const name = volume?.name && volume.name !== (volume.display || volume.path) ? volume.name : '';
        // 没有容量数据的可能是网络盘或移动盘，不写成本地磁盘。
        return drive ? (name || (volume ? '本地磁盘' : '磁盘')) + ' (' + drive.toUpperCase() + ')' : path;
    }
    // 只列能放文件的磁盘。启动分区和软件包的挂载点仍然可以从文件夹里进去。
    function drives(source) {
        if (source.object_storage) return [];
        const main = mainDisks({disks: source.volumes}).map(volume => volume.path), base = source.baseRoots || source.roots || [];
        const roots = [...new Set([...base, ...main])].sort();
        return source.platform === 'windows' ? roots.filter(path => /[a-z]:/i.test(path)) : roots;
    }
    const spaceText = info => Number.isFinite(info?.available) ? (info.freeEstimated ? '约剩 ' : '剩 ') + size(info.available) : '';
    function railRows() {
        const rows = [], byName = (a, b) => a.name.localeCompare(b.name, 'zh-CN') || a.id.localeCompare(b.id);
        const place = (source, path, label, more = {}) => rows.push({source: source.id, connection: source.connection || '', path, label,
            off: source.status === 'offline', owner: ownerId(source), ...more});
        const space = info => info && {used: info.used, total: info.total, text: spaceText(info), stale: !!info.stale, near: !!(info.cloud && quotaPressure(info.cloud))};
        const quick = sources.flatMap(source => (source.shortcuts || []).map(shortcut => [source, shortcut]));
        if (quick.length) rows.push({group: '快速访问'});
        for (const [source, shortcut] of quick) place(source, shortcut.path, shortcut.name, {key: 'quick/' + shortcut.id, icon: 'folder'});
        rows.push({group: '设备', refresh: true});
        for (const source of sources.filter(item => !isCloud(item)).sort((a, b) => (b.id === 'local') - (a.id === 'local') || byName(a, b))) {
            const roots = source.status === 'offline' ? [] : drives(source);
            if (!initializedRoots && source.kind === 'peer' && active?.location.source !== source.id) collapsedRoots.add(source.id);
            const state = deviceState(ownerId(source)), open = !collapsedRoots.has(source.id);
            place(source, defaultLocation(source).path, source.name, {key: 'device/' + source.id, thread: true, open: roots.length ? open : null,
                state: source.id === 'local' || (source.status !== 'offline' && state.tone === 'good') ? '' : state.tone === 'good' ? '离线' : state.label});
            if (open) for (const path of roots)
                place(source, path, volumeLabel(source, exactVolume(source, path), path), {key: 'drive/' + source.id + path, icon: 'drive', drive: true, space: space(capacityInfo(source, path, true))});
        }
        if (sources.some(source => !isCloud(source))) initializedRoots = true;
        const clouds = sources.filter(isCloud).sort((a, b) => ownerId(a).localeCompare(ownerId(b)) || byName(a, b));
        if (clouds.length) rows.push({group: '云盘'});
        for (const source of clouds) place(source, source.path, source.remote_name || source.name, {key: 'cloud/' + source.id, thread: true, icon: 'cloud',
            state: source.status === 'offline' ? '连不上' : '', space: space(capacityInfo(source, source.path, true)), note: '由 ' + (source.owner_name || deviceName(ownerId(source))) + ' 连接'});
        return rows;
    }
    function railRow(row) {
        if (row.group) {
            const refresh = row.refresh && plain('refresh', '刷新位置', () => { loadSources(true); refreshCloud(true); }, 'fx-x');
            if (refresh) refresh.id = 'storage-refresh';
            return make('div', 'fx-group', make('span', '', row.group), refresh);
        }
        const {space} = row, note = make('span', 'meta' + (space?.near && !row.state ? ' near' : ''), row.state || (space?.near ? '限额快用完' : space?.text) || '');
        const label = make('span', 'grow cut', row.label), image = row.icon && icon(row.icon);
        if (row.icon === 'folder') image.classList.add('dir');
        const node = make('button', 'fx-loc', row.thread && WeviarUI.thread(colorKey(row.owner)), image, space && Number.isFinite(space.total) && space.total > 0
            ? make('span', 'fx-cap', make('span', '', label, note), WeviarUI.meter(space.used, space.total, row.label + ' 占用')) : label, !(space?.total > 0) && note.textContent && note);
        node.type = 'button';
        node.disabled = row.off;
        Object.assign(node.dataset, {source: row.source, path: row.path, key: row.key});
        node.toggleAttribute('data-drive', !!row.drive);
        node.title = [row.label === row.path ? '' : row.label, row.path, row.note, space?.near ? space.text : '', space?.stale ? '容量是上次读到的' : ''].filter(Boolean).join('，');
        const location = {source: row.source, path: row.path, ...(row.connection ? {connection: row.connection} : {})};
        node.addEventListener('click', () => {
            clickedPlace = row.key;
            openTree(false);
            navigate(active, location);
        });
        if (!row.off) hintWarm(node, location);
        if (!row.key.startsWith('device/')) return node;
        const toggle = row.open !== null && plain('next', (row.open ? '收起 ' : '展开 ') + row.label + ' 的磁盘', () => {
            if (row.open) collapsedRoots.add(row.source); else collapsedRoots.delete(row.source);
            renderRail();
        }, '');
        if (toggle) {
            toggle.dataset.key = 'open/' + row.source;
            toggle.setAttribute('aria-expanded', String(row.open));
        }
        return make('div', 'fx-node', toggle, node);
    }
    function renderRail() {
        const rows = railRows(), stamp = JSON.stringify(rows), rail = ui('rail');
        if (stamp !== railStamp) {
            railStamp = stamp;
            const held = rail.contains(document.activeElement) ? document.activeElement.dataset.key || '#' + document.activeElement.id : '', scroll = rail.scrollTop;
            rail.replaceChildren(...rows.map(railRow));
            rail.scrollTop = scroll;
            if (held) (held[0] === '#' ? rail.querySelector(held) : [...rail.querySelectorAll('[data-key]')].find(node => node.dataset.key === held))?.focus({preventScroll: true});
        }
        const refresh = $('storage-refresh');
        if (refresh) refresh.disabled = loadingSources;
        highlightRail();
    }
    // 只标一处：先看刚点过的，再看路径完全一致的，都没有就标所在的磁盘或设备。
    function highlightRail() {
        const location = active?.location, source = sourceOf(location), rows = [...ui('rail').querySelectorAll('.fx-loc')].filter(node => node.dataset.source === location?.source);
        const exact = rows.filter(node => node.dataset.path === (location.path ?? '') && !location.object && !location.native_path);
        const volume = source && !isCloud(source) && findVolume({...source, volumes: rows.filter(node => 'drive' in node.dataset).map(node => ({path: node.dataset.path}))}, location.path || '');
        const chosen = exact.find(node => node.dataset.key === clickedPlace) || exact[0] || rows.find(node => 'drive' in node.dataset && node.dataset.path === volume?.path) || rows.find(node => /^(device|cloud)\//.test(node.dataset.key));
        for (const node of ui('rail').querySelectorAll('.fx-loc')) {
            if (node === chosen) node.setAttribute('aria-current', 'location');
            else node.removeAttribute('aria-current');
        }
    }
    function openTree(open) {
        ui('fx').toggleAttribute('data-tree', open);
        ui('tree').setAttribute('aria-expanded', String(open));
    }

    /* 一栏：地址、表头、列表和状态 */
    // Cached native-path previews contain canonical display paths, not native
    // paths. Do not navigate using them before the server resolves the input.
    const derivedNavigation = pane => !pane.location.native_path && validLocation(pane.location);
    const fileIcon = entry => {
        const node = icon(entry.directory ? 'folder' : fileKind(entry)[0]);
        if (entry.directory) node.classList.add('dir');
        return node;
    };
    function fileKind(entry) {
        if (entry.directory) return ['folder', '文件夹'];
        const type = entry.type || '';
        return kinds.get(type) || ['file', type ? type.toUpperCase() + ' 文件' : '文件'];
    }

    function openEntry(pane, entry) {
        if (!entry || entry.path_error) return;
        if (!entry.directory) return showInfo(pane, entry);
        if (!derivedNavigation(pane)) return;
        if (entry.object) {
            if (pane.nativeParents.size > 128) pane.nativeParents.delete(pane.nativeParents.keys().next().value);
            pane.nativeParents.set(JSON.stringify(entry.object), {...pane.location});
            if (pane.nativeNames.size > 128) pane.nativeNames.delete(pane.nativeNames.keys().next().value);
            pane.nativeNames.set(JSON.stringify(entry.object), entry.name);
        }
        navigate(pane, entryLocation(pane, entry));
    }

    function editAddress(pane) {
        const source = findSource(pane), {path} = pane.dom;
        if (!source || source.object_storage || pane.editing) return;
        pane.editing = true;
        const input = make('input');
        input.setAttribute('aria-label', '输入路径');
        input.spellcheck = false;
        input.value = pathText(pane.location);
        const leave = () => { pane.editing = false; pane.dom.addressStamp = ''; drawAddress(pane); };
        input.addEventListener('keydown', event => {
            if (event.isComposing) return;
            if (event.key === 'Enter') {
                event.preventDefault();
                pane.dom.addressStamp = '';
                navigate(pane, {...defaultLocation(source), path: wirePath(source, input.value.trim())});
                pane.dom.list.focus({preventScroll: true});
            } else if (event.key === 'Escape') {
                event.preventDefault();
                leave();
                pane.dom.list.focus({preventScroll: true});
            }
        });
        input.addEventListener('blur', () => { if (pane.editing && pane.dom?.path === path) leave(); });
        path.replaceChildren(input);
        input.focus();
        input.select();
    }

    function drawAddress(pane) {
        if (pane.editing) return;
        const {path} = pane.dom, source = findSource(pane), usable = derivedNavigation(pane), location = pane.location;
        const crumbs = [[source?.name || location.source, source && defaultLocation(source)]];
        // 设备名已经指向的那一层不再重复写。
        for (const [i, crumb] of (pane.result?.breadcrumbs || []).entries())
            if (i || (crumb.path !== source?.path && !(source?.platform === 'windows' && crumb.path === '/'))) crumbs.push([crumb.name.replace(/^([a-z]:)[\\/]$/i, '$1'), {...location, path: crumb.path}]);
        if (!pane.result && location.path) crumbs.push([pathText(location), null]);
        if (location.object) crumbs.push([title(pane), null]);
        const stamp = JSON.stringify([crumbs, usable, ownerId(source), !!source?.object_storage]);
        if (pane.dom.addressStamp === stamp) return;
        pane.dom.addressStamp = stamp;
        const go = (target, i) => { if (target && (!i || derivedNavigation(pane))) navigate(pane, target); };
        const steps = crumbs.map(([name, target], i) => {
            const control = button(name, () => go(target, i));
            control.disabled = !target || (i > 0 && !usable);
            return make('span', '', i > 0 && icon('next'), control);
        });
        const more = plain('more', '上面的几级', () => menu(crumbs.slice(0, Number(more.dataset.hidden)).map(([text, target], i) => ({text, off: !target || (i > 0 && !usable), run: () => go(target, i)})), more), '');
        pane.dom.crumbs = make('div', '', more, ...steps);
        path.replaceChildren(tint(source), pane.dom.crumbs, source && !source.object_storage ? plain('pen', '输入路径', () => editAddress(pane), '') : '');
        fitCrumbs(pane);
    }
    // 放不下时从左边收起几级，收起的可以在「…」里选。
    function fitCrumbs(pane) {
        const box = pane.dom?.crumbs;
        if (!box?.isConnected || !box.clientWidth) return;
        const [more, ...steps] = box.children;
        for (const node of steps) node.hidden = false;
        more.hidden = true;
        box.removeAttribute('data-tight');
        let count = 0;
        while (count < steps.length - 1 && box.scrollWidth > box.clientWidth) {
            more.hidden = false;
            steps[count++].hidden = true;
        }
        more.dataset.hidden = count;
        // 最后一级自己也放不下时才截短。
        box.toggleAttribute('data-tight', box.scrollWidth > box.clientWidth);
    }
    const fitting = new ResizeObserver(entries => { for (const pane of [primary, secondary]) if (entries.some(entry => entry.target === pane?.dom?.path)) fitCrumbs(pane); });

    function buildPane(pane) {
        const tool = (name, label, run) => plain(name, label, run, 'btn');
        const back = tool('back', '后退', () => step(pane, -1)), forward = tool('next', '前进', () => step(pane, 1));
        const up = tool('up', '上一级', () => goUp(pane)), refresh = tool('refresh', '刷新', () => reload(pane));
        forward.dataset.extra = refresh.dataset.extra = '';
        const path = make('div', 'fx-path');
        fitting.observe(path);
        path.addEventListener('click', event => { if (!event.target.closest('button,input')) editAddress(pane); });
        const input = make('input');
        input.type = 'search';
        input.placeholder = '筛选';
        input.autocomplete = 'off';
        input.setAttribute('aria-label', '筛选当前文件夹');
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
        input.addEventListener('keydown', event => {
            if (event.key !== 'ArrowDown' || !pane.result?.entries.length) return;
            event.preventDefault();
            pane.dom.list.focus();
        });
        const head = make('div', 'fx-head', ...Object.keys(columns).map(field => {
            const control = textButton(columns[field], () => setSort(pane, field), '');
            control.dataset.field = field;
            return control;
        }));
        const note = make('p', 'note'), list = make('div', 'fx-list'), blank = make('div', 'fx-blank'), pager = make('div', 'fx-pager');
        list.id = 'fx-' + pane.id;
        list.tabIndex = 0;
        list.setAttribute('role', 'listbox');
        list.setAttribute('aria-multiselectable', 'true');
        list.addEventListener('click', event => {
            const row = event.target.closest('[data-i]');
            if (!row) return clearSelection(pane);
            const index = Number(row.dataset.i), entry = pane.result?.entries[index];
            // 触屏上点一下就打开文件夹，长按出菜单。
            if (event.pointerType === 'touch' && entry?.directory && !pane.selected.size) return openEntry(pane, entry);
            choose(pane, index, {range: event.shiftKey, toggle: event.ctrlKey || event.metaKey});
        });
        list.addEventListener('dblclick', event => {
            const row = event.target.closest('[data-i]');
            if (row && !event.ctrlKey && !event.shiftKey && !event.metaKey) openEntry(pane, pane.result?.entries[row.dataset.i]);
        });
        list.addEventListener('keydown', event => listKeys(event, pane));
        list.addEventListener('contextmenu', event => {
            event.preventDefault();
            const row = event.target.closest('[data-i]') || (!event.button && pane.selected.size && document.getElementById(list.id + '-' + pane.mark));
            const at = row && event.target === list ? row.getBoundingClientRect() : null;
            paneMenu(pane, row ? Number(row.dataset.i) : -1, at ? {left: at.left + 40, top: at.bottom} : {left: event.clientX, top: event.clientY});
        });
        list.addEventListener('dragstart', event => startDrag(event, pane));
        const count = make('span'), busyNote = make('span', 'fx-late', '正在刷新'), sum = make('span', 'grow cut'), space = make('span', 'fx-space');
        const section = make('section', 'fx-pane', make('div', 'fx-addr', back, forward, up, refresh, path, make('label', 'search', icon('search'), input)),
            head, note, make('div', 'fx-area', list, blank), pager, make('footer', 'fx-foot meta', count, busyNote, sum, space));
        section.dataset.pane = pane.id;
        section.addEventListener('pointerdown', () => focusPane(pane));
        section.addEventListener('focusin', () => focusPane(pane));
        pane.dom = {section, back, forward, up, path, input, head, note, list, blank, pager, count, busyNote, sum, space, drawn: undefined, view: '', page: '', folder: '', addressStamp: '', spaceStamp: '', blankStamp: '', pagerStamp: ''};
        return section;
    }

    function mountPanes() {
        const host = ui('panes');
        for (const pane of tabs) if (pane !== primary) pane.dom = null;
        const panes = [primary, secondary].filter(Boolean);
        host.toggleAttribute('data-two', !!secondary);
        host.style.setProperty('--n', String(panes.length));
        host.replaceChildren(...panes.map(buildPane));
        for (const pane of panes) drawPane(pane);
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

    function fileRow(pane, entry, index) {
        const list = pane.view === 'list', stamp = WeviarUI.stamp(entry.modified), bytes = entry.directory || !Number.isFinite(entry.size) ? '' : size(entry.size);
        const row = list ? make('div', 'fx-row', make('span', 'fx-name', fileIcon(entry), make('span', 'cut', entry.name)), make('span', 'cut', stamp), make('span', 'cut', fileKind(entry)[1]), make('span', 'cut', bytes))
            : make('div', 'fx-card', fileIcon(entry), make('span', '', entry.name));
        row.id = 'fx-' + pane.id + '-' + index;
        row.dataset.i = index;
        row.dataset.path = entry.path || '';
        row.setAttribute('role', 'option');
        row.setAttribute('aria-selected', 'false');
        row.title = entry.path_error || [entry.name, list ? '' : [stamp, bytes].filter(Boolean).join('，')].filter(Boolean).join('\n');
        row.toggleAttribute('data-bad', !!entry.path_error);
        row.draggable = !entry.path_error;
        if (entry.directory && !entry.path_error && derivedNavigation(pane)) hintWarm(row, entryLocation(pane, entry));
        return row;
    }

    function drawFiles(pane) {
        const {dom, result, location} = pane, {list} = dom, grid = pane.view === 'grid';
        const folder = JSON.stringify([location.source, location.connection, location.path ?? null, location.object || null]);
        // 筛选、排序和翻页时先留着旧内容并变淡，读到新的再换。换文件夹时不留。
        const waiting = !result && pane.loading && dom.folder === folder && list.childElementCount > 0;
        list.toggleAttribute('data-stale', waiting);
        list.classList.toggle('fx-grid', grid);
        list.setAttribute('aria-label', title(pane) + ' 里的文件');
        dom.head.hidden = grid;
        if (!waiting && (dom.drawn !== result || dom.view !== pane.view)) {
            const scroll = dom.page === pane.shown && dom.folder === folder && dom.view === pane.view ? list.scrollTop : 0;
            list.replaceChildren(...(result?.entries || []).map((entry, i) => fileRow(pane, entry, i)));
            list.scrollTop = scroll;
            Object.assign(dom, {drawn: result, view: pane.view, page: pane.shown});
        }
        dom.folder = folder;
        for (const control of dom.head.children) {
            const on = control.dataset.field === pane.sort, down = on && pane.order === 'desc', name = columns[control.dataset.field];
            if (on !== control.childElementCount > 0) control.replaceChildren(name, ...(on ? [icon('up')] : []));
            control.toggleAttribute('data-desc', down);
            control.setAttribute('aria-label', '按' + name + '排序' + (on ? down ? '，现在是降序' : '，现在是升序' : ''));
        }
        drawBlank(pane, waiting);
        drawPager(pane);
    }

    function drawBlank(pane, waiting) {
        const {dom, result} = pane, phone = findSource(pane)?.platform === 'android' && result?.object_storage && !pane.location.object && !pane.query && !pane.error;
        const shared = phone && result.entries.some(row => row.system_directory && row.enabled && row.granted);
        dom.note.hidden = !phone;
        if (phone) put(dom.note, shared ? '只显示手机已经开放的文件夹。在手机的「织域 → 存储 → 开放目录」里可以增减。'
            : '想看手机里的其他文件，在手机的「织域 → 存储」里点「向织域开放手机文件夹」，选好后回到这里刷新。');
        const text = result?.entries.length || waiting ? '' : !result ? pane.error || 'loading' : pane.query ? '没有匹配的文件' : phone ? '手机还没有开放文件夹' : '这个文件夹是空的';
        const stamp = JSON.stringify([text, !!pane.error, !result]);
        if (dom.blankStamp === stamp) return;
        dom.blankStamp = stamp;
        dom.blank.hidden = !text;
        dom.blank.replaceChildren(!text ? '' : result ? make('p', 'sub', text) : !pane.error ? make('p', 'sub fx-late', '正在读取…')
            : make('div', 'empty', make('b', '', '打不开这个文件夹'), make('p', '', text), textButton('重新读取', () => browse(pane))));
    }

    function drawPager(pane) {
        const {pager} = pane.dom, page = pane.cursors.length, more = pane.result?.next != null, usable = derivedNavigation(pane);
        pager.hidden = !pane.result || (page < 2 && !more);
        const stamp = JSON.stringify([page, more, usable, pager.hidden]);
        if (pane.dom.pagerStamp === stamp) return;
        pane.dom.pagerStamp = stamp;
        const turn = (label, enabled, run) => {
            const control = textButton(label, () => { if (derivedNavigation(pane)) { run(); browse(pane); } });
            control.disabled = !enabled || !usable;
            return control;
        };
        pager.replaceChildren(turn('上一页', page > 1, () => pane.cursors.pop()), make('span', 'sub', '第 ' + page + ' 页'),
            turn('下一页', more, () => pane.cursors.push(pane.result.next)));
    }

    function drawCapacity(pane) {
        if (!pane.dom) return;
        const source = findSource(pane), info = capacityInfo(source, pane.location.path || ''), cloud = info?.cloud, near = !!cloud && quotaPressure(cloud);
        const known = info?.total > 0 && Number.isFinite(info.used), text = !info || !Number.isFinite(info.available) ? ''
            : spaceText(info) + (known ? '，共 ' + size(info.total) : '') + (info.stale ? '（上次读到）' : '');
        const today = cloud && ['upload', 'download'].map(way => (way === 'upload' ? '今天上传 ' : '今天下载 ') + size(cloud.usage[way].today)
            + (cloud.policy[way + '_day_limit'] == null ? '' : '，还能用 ' + size(cloud.usage[way].day_remaining))).join('；');
        const stamp = JSON.stringify([text, info?.used, info?.total, near, today, info?.display]);
        if (pane.dom.spaceStamp === stamp) return;
        pane.dom.spaceStamp = stamp;
        pane.dom.space.replaceChildren(near ? make('span', 'near', '限额快用完了') : '', known ? WeviarUI.meter(info.used, info.total, '容量占用') : '', make('span', '', text));
        pane.dom.space.title = [info && !cloud ? info.display || info.path : '', today].filter(Boolean).join('；');
    }

    function drawSelection(pane) {
        const {dom, result} = pane;
        if (!dom) return;
        const entries = result?.entries || [], chosen = picked(pane), bytes = chosen.reduce((sum, entry) => sum + (entry.directory ? 0 : entry.size || 0), 0);
        dom.section.toggleAttribute('data-act', pane === active);
        pane.mark = Math.max(0, Math.min(pane.mark, entries.length - 1));
        for (const row of dom.list.children) {
            const index = Number(row.dataset.i), on = String(!!result && pane.selected.has(index));
            if (row.getAttribute('aria-selected') !== on) row.setAttribute('aria-selected', on);
            row.toggleAttribute('data-mark', index === pane.mark);
        }
        if (entries.length) dom.list.setAttribute('aria-activedescendant', dom.list.id + '-' + pane.mark);
        else dom.list.removeAttribute('aria-activedescendant');
        put(dom.count, !result ? '' : pane.query ? '匹配 ' + result.matched + ' 项，共 ' + result.total + ' 项' : result.total + ' 个项目');
        dom.busyNote.hidden = !pane.loading || !result;
        put(dom.sum, pane.error && result ? '没有刷新成功，显示的是上次的内容：' + pane.error : chosen.length ? '已选 ' + chosen.length + ' 项' + (bytes ? '，' + size(bytes) : '') : '');
        dom.sum.classList.toggle('near', !!pane.error && !!result);
        dom.sum.title = pane.error && result ? pane.error : '';
        if (pane.reveal && result) {
            pane.reveal = false;
            dom.list.children[pane.mark]?.scrollIntoView({block: 'nearest'});
        }
    }

    function drawPane(pane) {
        const {dom} = pane;
        if (!dom) return;
        dom.back.disabled = pane.index === 0;
        dom.forward.disabled = pane.index >= pane.history.length - 1;
        dom.up.disabled = !pane.result || !derivedNavigation(pane) || !parentLocation(pane);
        if (dom.input.value !== pane.query) dom.input.value = pane.query;
        dom.section.setAttribute('aria-label', (!secondary ? '' : pane === secondary ? '右栏，' : '左栏，') + title(pane));
        drawAddress(pane);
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

    /* 选择。只改标记，不重画列表，双击和拖动才不会被打断。 */
    function choose(pane, index, {range = false, toggle = false} = {}) {
        const entry = pane.result?.entries[index];
        if (!entry) return;
        focusPane(pane);
        if (range) {
            if (!toggle) pane.selected = new Set();
            const anchor = Math.max(0, Math.min(pane.anchor, pane.result.entries.length - 1));
            for (let i = Math.min(anchor, index); i <= Math.max(anchor, index); i++) pane.selected.add(i);
        } else {
            if (!toggle) pane.selected = new Set([index]);
            else if (!pane.selected.delete(index)) pane.selected.add(index);
            pane.anchor = index;
        }
        mark(pane, index);
        toolbar();
        if (entry.path_error && pane.selected.has(index)) notify(entry.path_error, 'warn');
    }
    function mark(pane, index) {
        pane.mark = index;
        pane.reveal = true;
        drawSelection(pane);
    }

    // 大图标一行放几个，由实际位置算。
    function across(list) {
        const top = list.firstElementChild?.offsetTop;
        const next = [...list.children].findIndex(row => row.offsetTop !== top);
        return next < 1 ? Math.max(1, list.childElementCount) : next;
    }
    let typed = '', typedAt = 0;
    function listKeys(event, pane) {
        if (event.isComposing || !pane.dom || shortcut(event, pane)) return;
        const {list} = pane.dom, entries = pane.result?.entries || [], last = entries.length - 1, mod = event.ctrlKey || event.metaKey, {key} = event;
        const grid = pane.view === 'grid', row = grid && last >= 0 ? across(list) : 1, tall = list.children[0]?.offsetHeight || 32;
        const screen = Math.max(1, Math.floor(list.clientHeight / (tall + (grid ? 4 : 0))) - 1) * row;
        const moves = {ArrowDown: row, ArrowUp: -row, PageDown: screen, PageUp: -screen, Home: -Infinity, End: Infinity, ...(grid ? {ArrowRight: 1, ArrowLeft: -1} : {})};
        if (key === 'F5' && !mod) reload(pane);
        else if (key === 'Escape' && pane.selected.size) clearSelection(pane);
        else if (last < 0 || event.altKey) return;
        else if (Object.hasOwn(moves, key)) {
            const to = pane.selected.size || mod || Math.abs(moves[key]) === Infinity ? Math.max(0, Math.min(last, pane.mark + moves[key])) : pane.mark;
            if (mod && !event.shiftKey) mark(pane, to);
            else choose(pane, to, {range: event.shiftKey});
        } else if (key === ' ') choose(pane, pane.mark, {toggle: mod, range: event.shiftKey});
        else if (key === 'Enter') {
            if (pane.selected.size > 1) return;
            openEntry(pane, picked(pane)[0] || entries[pane.mark]);
        } else if (key.length === 1 && key !== '/' && !mod) {
            // 连续输入文字时跳到名称以它开头的条目，重复同一个字母时依次往下找。
            const now = Date.now(), letter = key.toLocaleLowerCase();
            typed = now - typedAt < 800 && typed !== letter ? typed + letter : letter;
            typedAt = now;
            const from = pane.mark + (typed.length === 1 && pane.selected.size ? 1 : 0);
            const found = entries.map((_, i) => (from + i) % entries.length).find(i => entries[i].name.toLocaleLowerCase().startsWith(typed));
            if (found !== undefined) choose(pane, found);
        } else return;
        event.preventDefault();
    }

    function shortcut(event, pane) {
        const key = event.key.toLowerCase(), mod = (event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey, alt = event.altKey && !event.ctrlKey && !event.metaKey;
        if (mod && key === 'c' && pane.selected.size && !String(getSelection())) copySelection();
        else if (mod && key === 'v' && clipboard) paste(pane);
        else if (mod && key === 'a' && pane.result) {
            pane.selected = new Set(pane.result.entries.keys());
            drawSelection(pane);
            toolbar();
        } else if (mod && key === 't') addTab();
        else if (alt && key === 'arrowleft') step(pane, -1);
        else if (alt && key === 'arrowright') step(pane, 1);
        else if (alt && key === 'arrowup') goUp(pane);
        else if (alt && key === 'enter' && pane.selected.size === 1) showInfo(pane, picked(pane)[0]);
        else if (key === 'backspace' && !event.ctrlKey && !event.metaKey && !event.altKey) { if (pane.index) step(pane, -1); else goUp(pane); }
        else return false;
        event.preventDefault();
        return true;
    }

    /* 菜单 */
    // 位置给出坐标，或者给一个按钮，菜单就贴在它下面。
    function menu(items, at) {
        const popup = ui('menu'), rect = at instanceof Element ? at.getBoundingClientRect() : null;
        menuOpener = rect ? at : document.activeElement;
        popup.replaceChildren(...items.filter((item, i) => item !== false && (item || items[i + 1])).map(item => {
            if (!item) return make('hr');
            const control = make('button', '', item.ai && icon('weave'), make('span', 'grow', item.text), item.checked && icon('check'));
            control.type = 'button';
            control.setAttribute('role', item.checked === undefined ? 'menuitem' : 'menuitemradio');
            if (item.checked !== undefined) control.setAttribute('aria-checked', String(!!item.checked));
            control.disabled = !!item.off;
            control.title = item.hint || '';
            control.toggleAttribute('data-ai', !!item.ai);
            control.addEventListener('click', () => { closeMenu(); item.run(); });
            return control;
        }));
        popup.hidden = false;
        popup.style.left = Math.max(4, Math.min(rect ? rect.left : at.left, innerWidth - popup.offsetWidth - 6)) + 'px';
        popup.style.top = Math.max(4, Math.min(rect ? rect.bottom + 4 : at.top, innerHeight - popup.offsetHeight - 6)) + 'px';
        popup.focus({preventScroll: true});
    }
    function closeMenu() {
        if (ui('menu').hidden) return;
        const held = ui('menu').contains(document.activeElement);
        ui('menu').hidden = true;
        if (held && menuOpener?.isConnected) menuOpener.focus({preventScroll: true});
        menuOpener = null;
    }
    function menuKeys(event) {
        const items = [...ui('menu').querySelectorAll('button:not(:disabled)')], at = items.indexOf(document.activeElement);
        const to = {ArrowDown: at + 1, ArrowUp: at < 0 ? -1 : at - 1, Home: 0, End: items.length - 1}[event.key];
        if (event.key === 'Escape' || event.key === 'Tab') closeMenu();
        else if (to === undefined || !items.length) return;
        else items[(to + items.length) % items.length].focus();
        event.preventDefault();
        event.stopPropagation();
    }

    function sortMenu() {
        const pane = active;
        if (!pane) return;
        menu([...Object.entries(columns).map(([key, text]) => ({text, checked: pane.sort === key, run: () => setSort(pane, key, pane.order)})), null,
            {text: '升序', checked: pane.order === 'asc', run: () => setSort(pane, pane.sort, 'asc')},
            {text: '降序', checked: pane.order === 'desc', run: () => setSort(pane, pane.sort, 'desc')}], ui('sortBtn'));
    }

    function paneMenu(pane, index, at) {
        focusPane(pane);
        if (index >= 0 && !pane.selected.has(index)) choose(pane, index);
        if (index < 0) clearSelection(pane);
        const entries = picked(pane), single = entries.length === 1 ? entries[0] : null, across = secondary && (pane === secondary ? primary : secondary);
        const group = selection(pane), folder = single?.directory && !single.path_error && derivedNavigation(pane) ? entryLocation(pane, single) : index < 0 ? pane.location : null;
        const source = findSource(pane), computer = folder && ready(pane) && !isCloud(source) && !source.object_storage, device = ownerId(source);
        const here = computer ? [{text: '在这里新建会话', off: !agentProviders(agentTarget(device)).length, hint: '', run: () => startHere(folder, (id, path) => { agentsView(); move({active: AGENTS}); agentPage.start({device: id, path}); })},
            {text: '在这里打开终端', run: () => startHere(folder, openTerminalAt)}] : [];
        const paths = (index < 0 ? [pane.location] : entries.map(entry => entryLocation(pane, entry))).map(pathText).filter(Boolean);
        const tell = WeviarUI.assistantReady() && {text: '交给中控', ai: true, off: !paths.length, run: () => WeviarUI.draft(source.name + ' 上的 ' + paths.slice(0, 5).join('、') + (paths.length > 5 ? ' 等 ' + paths.length + ' 项' : '') + '，')};
        const copyPaths = {text: '复制路径', off: !paths.length, run: () => copyValue(paths.join('\n'))};
        if (index < 0) return menu([
            {text: '粘贴', off: ui('pasteBtn').disabled, run: () => paste(pane)},
            clipboard && canChooseExecutor(clipboard, pane.location) && copyDestination(pane) && {text: '指定由哪台设备复制', run: () => chooseExecutor(clipboard, pane.location, at)},
            {text: '新建文件夹', off: ui('mkdir').disabled, run: makeFolder}, {text: '刷新', run: () => reload(pane)}, null, ...here, copyPaths, tell], at);
        menu([
            single && {text: '打开', off: !single.directory || !!single.path_error || !derivedNavigation(pane), run: () => openEntry(pane, single)},
            single?.directory && {text: '在新标签页打开', off: !folder, run: () => addTab(folder)}, null,
            {text: '复制', off: !group, run: copySelection},
            across && {text: '复制到另一栏', off: !group || !copyDestination(across), run: crossCopy},
            across && group && copyDestination(across) && canChooseExecutor(group, across.location) && {text: '指定由哪台设备复制', run: () => chooseExecutor(group, across.location, at)},
            copyPaths, null, ...here, tell, single && {text: '属性', run: () => showInfo(pane, single)}], at);
    }

    // 会话和终端要用系统自己的路径。显示的路径里个别字符可能换过，先向设备核对。
    async function startHere(location, run) {
        try {
            const page = await projectDirectory({...location}, null, () => true).response;
            if (!page.native_path) throw new Error('这一层不是实际的文件夹，请再往里选。');
            if (!validLocation(location)) throw new Error('连接已经变化，请重新打开这个文件夹。');
            const source = sourceOf(location);
            run(ownerId(source), page.native_path, source.connection);
        } catch (error) { notify(error.message, 'danger'); }
    }
    function openTerminalAt(id, path, connection) {
        const peer = id === LOCAL ? {endpoint: LOCAL} : findPeer(id);
        if (!peer) return notify('这台设备现在连不上', 'warn');
        openTab('sessions', peer);
        newTerminalSession({kind: 'sessions', endpoint: id}, path, connection);
    }

    function showInfo(pane, entry) {
        const source = findSource(pane), bytes = Number.isFinite(entry.size) && !entry.directory;
        const facts = [['类型', fileKind(entry)[1]], ['位置', make('span', '', WeviarUI.dev(colorKey(ownerId(source)), source?.name || ''), ' ', make('span', 'mono', pane.location.object ? title(pane) : pathText(pane.location)))],
            bytes && ['大小', size(entry.size) + (entry.size >= 1000 ? '（' + entry.size.toLocaleString('zh-CN') + ' 字节）' : '')], entry.modified && ['修改日期', WeviarUI.stamp(entry.modified)], entry.path_error && ['提示', entry.path_error]];
        ui('info-title').replaceChildren(fileIcon(entry), make('span', '', entry.name));
        ui('info-facts').replaceChildren(...facts.filter(Boolean).flatMap(([name, value]) => [make('dt', '', name), make('dd', '', value)]));
        ui('info').showModal();
    }

    const canMakeFolder = pane => ready(pane) && !isCloud(findSource(pane)) && copyDestination(pane);
    async function makeFolder() {
        const pane = active;
        if (!canMakeFolder(pane)) return;
        const parent = {...pane.location}, name = await WeviarUI.ask({title: '新建文件夹', label: '名称', value: '新建文件夹', confirmLabel: '新建文件夹'});
        if (!name) return;
        if (!validLocation(parent)) return notify('连接已经变化，没有新建文件夹', 'warn');
        try {
            const result = await api({action: 'storage-mkdir', location: parent, name});
            if (same(pane.location, parent)) pane.pick = {path: result.path || result.location?.path, object: result.location?.object};
            invalidateDestination(parent, {});
        } catch (error) { notify(error.message, 'danger'); }
    }

    /* 命令栏 */
    function toolbar() {
        const group = selection(), toLeft = active === secondary, grid = active?.view === 'grid';
        ui('copyBtn').disabled = !group;
        ui('pasteBtn').disabled = !clipboard || !validLocation(clipboard.from) || !copyDestination(active);
        ui('mkdir').disabled = !canMakeFolder(active);
        ui('mkdir').title = isCloud(findSource(active)) ? '云盘里不能在这里新建文件夹' : '';
        const cross = ui('crossCopy');
        cross.hidden = !secondary;
        cross.disabled = !group || !copyDestination(other());
        cross.title = !secondary ? '' : '复制到' + (toLeft ? '左栏' : '右栏');
        cross.querySelector('use').setAttribute('href', toLeft ? '#i-back' : '#i-next');
        ui('sortBtn').disabled = ui('viewBtn').disabled = ui('splitBtn').disabled = !active;
        put(ui('viewBtn').lastElementChild, grid ? '详细信息' : '大图标');
        ui('viewBtn').querySelector('use').setAttribute('href', grid ? '#i-rows' : '#i-parts');
        ui('splitBtn').setAttribute('aria-pressed', String(!!secondary));
        ui('limits').hidden = !activeCloud();
        const clip = ui('clipboard');
        clip.hidden = !clipboard;
        if (clipStamp !== clipboard) {
            clipStamp = clipboard;
            put(clip.firstElementChild, clipboard ? '已复制 ' + groupName(clipboard.items) : '');
        }
    }
    function activeCloud() {
        const source = findSource(active);
        return isCloud(source) ? capacityInfo(source, '')?.cloud : null;
    }

    /* 复制。一次选了多项时逐项提交，每项都是单独的后台任务。 */
    const groupName = items => items[0].name + (items.length > 1 ? ' 等 ' + items.length + ' 项' : '');
    // 有歧义的条目按路径复制可能拿错文件，所以选中里有它就整组不能复制。
    function selection(pane = active) {
        const entries = ready(pane) ? picked(pane) : [];
        if (!entries.length || entries.some(entry => entry.path_error)) return null;
        return {from: {...pane.location}, items: entries.map(entry => ({name: entry.name, directory: entry.directory, source: entryLocation(pane, entry)}))};
    }
    function copySelection() {
        const group = selection();
        if (!group) return;
        clipboard = group;
        toolbar();
        notify('已复制 ' + groupName(group.items) + '，到目标文件夹里粘贴');
    }
    function paste(pane = active, execution) { if (clipboard && copyDestination(pane)) startCopy(clipboard, pane.location, execution); }
    function crossCopy() { if (copyDestination(other())) startCopy(selection(), other().location); }

    async function startCopy(group, target, execution = {}) {
        if (!group || !validLocation(group.from) || !validLocation(target)) return;
        const destination = {...target};
        if (same(group.from, destination)) return notify('已经在这个文件夹里', 'warn');
        const items = group.items.filter(item => !same(item.source, destination));
        if (items.length < group.items.length) notify('文件夹不能复制到它自己里面', 'warn');
        if (!items.length) return;
        if (items.length > MANY && !await WeviarUI.confirm({title: '复制 ' + items.length + ' 项？', soft: true, confirmLabel: '复制 ' + items.length + ' 项',
            description: '每一项会单独排队。要复制整个文件夹时，回到上一级直接复制它会快很多。'})) return;
        const batch = {total: items.length, left: items.length, done: 0, other: 0, told: false, place: sourceOf(destination).name};
        for (const item of items) queue.push({key: 'queue/' + ++queueCount, item, destination, execution, batch, held: false, error: ''});
        drawJobs();
        pumpCopies();
    }

    // 一次提交一项，等它出现在任务列表里再交下一项。提交结果不明时不重发，只查任务列表。
    async function pumpCopies() {
        for (const row of [...queue]) if (!row.submitting && !row.error && !(validLocation(row.item.source) && validLocation(row.destination))) refuse(row, '连接已经变化，这一项没有复制');
        if (copying || awaitingStatus()) return;
        const row = queue.find(row => !row.error && !row.held && !busy(row.item.source, row.destination, row.execution.executor_device));
        if (!row) return;
        const {item, destination, execution, batch} = row;
        copying = row.submitting = true;
        drawJobs();
        ++statusRequest;
        try {
            const result = await api({action: 'storage-copy', source: item.source, destination, directory: item.directory, ...execution});
            unqueue(row);
            invalidateDestination(destination, {});
            const key = jobKey(result), phase = result.dispatch_phase;
            submittedJobs.set(key, {destination, batch, name: item.name});
            if (phase === 'unknown' || phase === 'pending') notify('还不确定执行设备有没有收到「' + item.name + '」，会自动再查', 'warn');
            else if (phase === 'rejected') notify(result.dispatch_error || '执行设备没有接收这次复制', 'danger');
            // 宽屏上把进度摆出来。窄屏的侧栏会盖住文件，只给提示。
            if (!batch.told && !WeviarUI.side.key && window.matchMedia('(min-width: 1201px)').matches) openActivity();
            if (!batch.told && !phase && !activity) notify('已开始复制 ' + (batch.total > 1 ? batch.total + ' 项' : item.name) + '，进度在「后台活动」里');
            batch.told = true;
            if (jobs.has(key) && jobs.get(key).phase !== 'running') receiveStatus({jobs: [...jobs.values()]});
        } catch (error) {
            // 有别的复制在进行时被拒绝，多半是占用同一个云盘或文件夹，等它结束再交一次。
            if (error.status && runningCount) {
                row.held = true;
                row.note = error.message;
                if (!batch.told) notify(error.message + '已经排队，轮到时自动开始。', 'warn');
                batch.told = true;
            } else if (error.status) refuse(row, error.message);
            else {
                unqueue(row);
                settle(batch, 'other', '不确定「' + item.name + '」有没有开始复制，先看「后台活动」里有没有它', 'warn');
            }
        } finally {
            copying = row.submitting = false;
            toolbar();
            drawJobs();
            refreshStatus();
        }
    }
    function unqueue(row) {
        const at = queue.indexOf(row);
        if (at >= 0) queue.splice(at, 1);
    }
    // 单独一项没有开始时提示原因就够了。一组里的留在后台活动，可以再试。
    function refuse(row, message) {
        if (row.batch.total === 1) unqueue(row);
        else row.error = message;
        settle(row.batch, 'other', message, 'danger');
        drawJobs();
    }
    function settle(batch, kind, message, tone) {
        batch[kind]++;
        batch.left--;
        if (batch.total === 1) notify(message, tone);
        else if (!batch.left) notify(batch.other ? batch.done + ' 项已复制到 ' + batch.place + '，另外 ' + batch.other + ' 项没有完成，原因在「后台活动」里' : batch.done + ' 项已复制到 ' + batch.place, batch.other ? 'warn' : 'good');
    }

    /* 拖动就是复制，不移动原文件。 */
    function startDrag(event, pane) {
        const row = event.target.closest?.('[data-i]');
        if (!row) return;
        const index = Number(row.dataset.i);
        if (!pane.selected.has(index)) choose(pane, index);
        const group = selection(pane);
        if (!group) return event.preventDefault();
        drag = {...group, pane};
        event.dataTransfer.effectAllowed = 'copy';
        event.dataTransfer.setData('text/plain', group.items.map(item => pathText(item.source) || item.name).join('\n'));
    }
    function dropPlace(target) {
        const node = target.closest?.('.fx-loc');
        if (node) {
            const source = sources.find(item => item.id === node.dataset.source);
            return node.disabled || !source || source.object_storage ? null : {node, location: {...defaultLocation(source), path: node.dataset.path}};
        }
        const list = target.closest?.('.fx-list'), pane = [primary, secondary].find(item => item?.dom?.list === list && list);
        if (!pane || !ready(pane)) return null;
        const row = target.closest('[data-i]'), index = Number(row?.dataset.i), entry = row && pane.result.entries[index];
        if (entry?.directory && !entry.path_error && !(pane === drag.pane && pane.selected.has(index))) return {node: row, location: entryLocation(pane, entry)};
        return copyDestination(pane) ? {node: list, location: pane.location} : null;
    }
    function watchDrag(host) {
        const over = node => { for (const old of host.querySelectorAll('[data-over]')) if (old !== node) old.removeAttribute('data-over'); node?.setAttribute('data-over', ''); };
        host.addEventListener('dragover', event => {
            // 从系统里拖来的文件这里收不了。拦住它，免得浏览器离开这个页面去打开文件。
            if (!drag) { if (event.dataTransfer.types.includes('Files')) { event.preventDefault(); event.dataTransfer.dropEffect = 'none'; } return; }
            const place = dropPlace(event.target), usable = place && !same(place.location, drag.from) && drag.items.every(item => !same(item.source, place.location));
            over(usable ? place.node : null);
            if (!usable) return;
            event.preventDefault();
            event.dataTransfer.dropEffect = 'copy';
        });
        host.addEventListener('drop', event => {
            const group = drag, place = group && dropPlace(event.target);
            drag = null;
            over(null);
            if (!place) return;
            event.preventDefault();
            startCopy(group, place.location);
        });
        document.addEventListener('dragend', () => { drag = null; over(null); });
    }

    /* 后台活动：右侧栏里的复制任务、排队的复制和本机更新。进度变化时只改文字和长度，不重建控件。 */
    function openActivity() {
        WeviarUI.side.open('activity', '后台活动', host => {
            const error = make('div', 'note', make('span', 'grow'), textButton('重试', refreshStatus));
            const waiting = make('p', 'line sub', WeviarUI.state('', 'warn'), link('#/', 'link', '去中控处理'));
            const update = make('div', 'job', make('div', 'line', make('b', 'grow cut', '更新本机的织域'), WeviarUI.state('处理中', 'busy')), make('p', 'sub'));
            const going = make('div'), none = make('p', 'sub', '现在没有进行中的后台活动。'), local = make('p', 'meta', '排队的项目只记在这个页面里，关闭页面后不会继续。');
            const past = make('div'), pastTitle = make('h3', '', '最近结束'), more = textButton('', () => { activity.all = true; drawJobs(); }, 'btn plain');
            error.dataset.tone = 'error';
            activity = {error, waiting, update, going, none, local, past, pastTitle, more, rows: new Map(), all: false};
            host.append(make('div', 'body activity', waiting, error, make('h3', '', '进行中'), update, going, local, none, pastTitle, past, more));
        }, () => { activity = null; detail = null; });
        drawJobs();
        if (Date.now() >= nextStatus) refreshStatus();
    }

    // 两端各是哪台设备。云盘写云盘名，颜色用连接它的设备。
    function jobEnd(location, id) {
        const source = String(location?.source || ''), cloud = /^(remote|cloud)\//.test(source);
        return [colorKey(id), cloud ? sources.find(item => item.id === source)?.name || location.name || source.replace(/^[^/]+\//, '') : deviceName(id)];
    }
    const jobPath = location => pathText(location) || location?.name || '根目录';
    function jobRow(key) {
        const name = make('b', 'grow cut'), state = WeviarUI.state('', 'none'), ends = make('div', 'job-ends'), path = make('p', 'meta cut job-path');
        const strand = make('span', 'strand', make('i')), text = make('span', 'sub grow'), files = make('div', 'job-files');
        const target = () => jobs.get(key), queued = () => queue.find(row => row.key === key);
        const stop = textButton('停止', () => { const job = target(); if (job) cancelJob(job); }, 'btn plain');
        const discard = textButton('放弃恢复', () => {
            const job = target();
            if (job) discardCheckpoint(job);
        }, 'btn plain');
        const expand = textButton('文件明细', () => {
            if (detail?.key === key) { detail = null; drawJobs(); }
            else if (target()) loadDetails(target());
        }, 'btn plain');
        const again = textButton('再试一次', () => {
            const row = queued();
            if (!row) return;
            row.error = row.note = '';
            row.batch.left++;
            row.batch.other--;
            drawJobs();
            pumpCopies();
        }, 'btn plain');
        const drop = textButton('', () => {
            const row = queued();
            if (!row || row.submitting) return;
            unqueue(row);
            if (!row.error) settle(row.batch, 'other', '已取消排队', 'good');
            drawJobs();
        }, 'btn plain');
        strand.setAttribute('role', 'progressbar');
        strand.setAttribute('aria-label', '复制进度');
        const root = make('div', 'job', make('div', 'line', name, state), ends, path, make('div', 'line', text, stop, discard, expand, again, drop), files);
        return {root, name, state, ends, path, strand, text, stop, discard, expand, again, drop, files, endStamp: '', detail: null, loading: null};
    }
    function drawJob(row, item, key) {
        const waiting = !item.phase, job = waiting ? {name: item.item.name, source: item.item.source, destination: item.destination} : item;
        const [label, tone] = !waiting ? transferState(job) : item.submitting ? ['提交中', 'busy'] : item.error ? ['失败', 'error'] : ['排队中', 'none'];
        put(row.name, '复制 ' + job.name);
        row.name.title = job.name;
        put(row.state, label);
        row.state.dataset.tone = tone;
        const ids = transferEnds(job), from = job.source && jobEnd(job.source, ids[0]), to = job.destination && jobEnd(job.destination, ids[1]);
        const stamp = JSON.stringify([from, to]);
        if (row.endStamp !== stamp) {
            row.endStamp = stamp;
            row.ends.replaceChildren(...(from && to ? [WeviarUI.dev(...from), row.strand, WeviarUI.dev(...to)] : [make('span'), row.strand, make('span')]));
            row.strand.style.setProperty('--c', WeviarUI.color(from?.[0] || colorKey(LOCAL)));
        }
        const ratio = waiting ? 0 : transferRatio(job);
        row.ends.hidden = waiting && !!item.error;
        row.strand.style.setProperty('--p', String(ratio));
        row.strand.setAttribute('aria-valuenow', String(Math.floor(ratio * 100)));
        const done = job.source ? '从 ' + jobPath(job.source) + ' 到 ' + jobPath(job.destination) : '到 ' + (job.target || (job.destination ? jobPath(job.destination) : '未知位置'));
        const runner = job.owner_device ? '，由 ' + (job.owner_name || deviceName(job.owner_device)) + ' 执行' : '';
        put(row.path, done + runner);
        row.path.title = done + runner;
        put(row.text, waiting ? item.submitting ? '正在确认复制任务' : item.error || item.note || '前面的复制完成后开始'
            : transferNote(job));
        row.stop.hidden = waiting || job.phase !== 'running';
        row.stop.disabled = cancelling.has(key);
        row.discard.hidden = waiting || job.mode !== 'native' || isDispatch(job) ||
            !['cancelled','error'].includes(job.phase) || job.checkpoint_discarded === true;
        row.discard.disabled = cancelling.has(key);
        row.expand.hidden = waiting;
        row.again.hidden = !waiting || !item.error;
        row.drop.hidden = !waiting || !!item.submitting;
        put(row.drop, waiting && item.error ? '移除' : '取消排队');
        const open = detail?.key === key ? detail : null;
        put(row.expand, open ? '收起' : '文件明细');
        if (row.detail !== open || row.loading !== open?.loading) {
            row.detail = open;
            row.loading = open?.loading;
            row.files.replaceChildren(...(open ? jobFiles(open) : []));
        }
        row.files.hidden = !open;
    }
    function jobFiles(open) {
        if (open.loading) return [make('p', '', '正在读取文件明细…')];
        if (open.error) return [make('p', '', open.error), make('div', 'line', textButton('重试', () => loadDetails(open.job, open.offset)))];
        const lines = open.entries.map(item => make('p', '', item.name + '：' + item.message));
        if (!lines.length) lines.push(make('p', '', '还没有文件记录。'));
        const pages = [open.offset && textButton('回到开头', () => loadDetails(open.job)), open.next != null && textButton('下一页', () => loadDetails(open.job, open.next))].filter(Boolean);
        return pages.length ? [...lines, make('div', 'line', ...pages)] : lines;
    }

    function place(host, nodes) {
        nodes.forEach((node, i) => { if (host.children[i] !== node) host.insertBefore(node, host.children[i] || null); });
        while (host.childElementCount > nodes.length) host.lastElementChild.remove();
    }
    function drawJobs() {
        drawActivity();
        if (!activity) return;
        const {rows, going, past} = activity, now = [], done = [], live = new Set();
        const held = going.contains(document.activeElement) || past.contains(document.activeElement) ? document.activeElement : null;
        for (const [key, item] of [...jobs, ...queue.map(row => [row.key, row])]) {
            live.add(key);
            let row = rows.get(key);
            if (!row) rows.set(key, row = jobRow(key));
            drawJob(row, item, key);
            (['running', 'queued'].includes(item.phase) || (!item.phase && !item.error) ? now : done).push(row.root);
            if (held === row.stop && row.stop.hidden) row.expand.focus({preventScroll: true});
        }
        for (const [key, row] of rows) if (!live.has(key)) { rows.delete(key); row.root.remove(); }
        place(going, now);
        const shown = activity.all ? done : done.slice(0, PAST);
        place(past, shown);
        activity.more.hidden = shown.length === done.length;
        put(activity.more, '显示更早的 ' + (done.length - shown.length) + ' 项');
        const phase = snapshot?.update?.phase, updating = ['downloading', 'switching'].includes(phase), waits = layout.active === HOME ? 0 : homePage()?.waiting?.() || 0;
        activity.update.hidden = !updating;
        put(activity.update.lastElementChild, phase === 'switching' ? '正在切换到新版本，页面会短暂断开' : '正在下载' + (snapshot?.update?.latest ? ' ' + snapshot.update.latest : ''));
        activity.none.hidden = now.length > 0 || updating;
        activity.local.hidden = !queue.some(row => !row.error);
        activity.pastTitle.hidden = !done.length;
        activity.error.hidden = !statusError;
        put(activity.error.firstElementChild, statusError);
        activity.waiting.hidden = !waits;
        put(activity.waiting.firstElementChild, waits + ' 件事等你确认');
        if (held && !held.isConnected) $('side-close')?.focus({preventScroll: true});
    }

    function canChooseExecutor(group, target) {
        if (!snapshot?.local?.capabilities?.includes('storage.explicit-dispatch.v1') || !group || !validLocation(target)) return false;
        return [...group.items.map(item => item.source), target].every(location => !location.object && !sourceOf(location)?.object_storage &&
            (location.source === 'local' || location.source.startsWith('peer/')));
    }
    function chooseExecutor(group, target, at) {
        const targets = [{id: 'local', name: deviceName(LOCAL)}];
        for (const peer of snapshot.peers || []) {
            const info = peer.result?.node || peer.last_node, source = sources.find(item => item.id === 'peer/' + peer.endpoint);
            if (source?.connection && source.status !== 'offline' && info?.capabilities?.includes('storage.explicit-dispatch.v1'))
                targets.push({id: peer.endpoint, name: source.name, connection: source.connection});
        }
        menu(targets.map(item => ({text: '由 ' + item.name + ' 复制',
            run: () => startCopy(group, target, {executor_device: item.id, ...(item.connection ? {executor_connection: item.connection} : {})})})), at);
    }

    async function cancelJob(job) {
        const key = jobKey(job);
        if (cancelling.has(key)) return;
        cancelling.add(key);
        drawJobs();
        try {
            await api({action: 'storage-cancel', ...jobRequest(job)});
            notify('正在停止复制 ' + job.name);
            await refreshStatus();
        } catch (error) { notify(error.message, 'danger'); }
        finally { cancelling.delete(key); drawJobs(); }
    }

    async function discardCheckpoint(job) {
        const key = jobKey(job);
        if (cancelling.has(key) || !await WeviarUI.confirm({title: '放弃恢复“' + job.name + '”？',
            description: '清除本机暂存的分块和云盘下载。已复制到目标的文件会保留。之后需要新建复制任务。',
            confirmLabel: '放弃恢复'})) return;
        cancelling.add(key);
        drawJobs();
        try {
            const result = await api({action: 'storage-discard', ...jobRequest(job)});
            if (!result.discarded) throw new Error('未确认暂存是否已清除，请刷新后核对。');
            notify('已清除本机暂存 ' + job.name, 'good');
            await refreshStatus();
        } catch (error) { notify(error.message, 'danger'); }
        finally { cancelling.delete(key); drawJobs(); }
    }

    async function loadDetails(job, offset = 0) {
        const request = {job, key: jobKey(job), offset, loading: true};
        detail = request;
        drawJobs();
        try {
            const data = await api({action: 'storage-results', ...jobRequest(job), offset});
            if (detail !== request) return;
            Object.assign(request, data);
        } catch (error) {
            if (detail === request) request.error = error.message;
        } finally {
            request.loading = false;
            if (detail === request) drawJobs();
            if (job.phase === 'unknown') refreshStatus();
        }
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
            next.set(key, latestAttempt(old, job));
        }
        // A damaged remote receipt is not evidence that the job disappeared.
        const warning = data.dispatch_warning || '';
        if (warning) {
            for (const [key, old] of jobs) {
                if (!next.has(key) && isDispatch(old)) next.set(key, old);
            }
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
        const changed = activity && (statusError !== warning || JSON.stringify([...previous.values()]) !== JSON.stringify([...jobs.values()]));
        needsStatusRead = false;
        statusError = warning;
        runningCount = localRunningCount = 0;
        for (const [key, job] of jobs) {
            if (job.phase === 'running') {
                runningCount++;
                if (!isDispatch(job)) localRunningCount++;
                continue;
            }
            const old = previous.get(key), mine = submittedJobs.get(key);
            if (!mine && old?.phase !== 'running' && !(isDispatch(job) && !old)) continue;
            invalidateDestination(job.destination || mine?.destination, job);
            if (detail?.key === key) loadDetails(job, detail.offset);
            if (mine) {
                submittedJobs.delete(key);
                if (job.phase === 'complete') settle(mine.batch, 'done', job.name + ' 已复制到 ' + mine.batch.place, 'good');
                else if (job.phase === 'unknown') settle(mine.batch, 'other', job.lifecycle_error, 'warn');
                else if (job.phase === 'cancelled') settle(mine.batch, 'other', '已停止复制 ' + job.name, 'warn');
                else settle(mine.batch, 'other', job.failure?.message || job.error || job.name + ' 没有复制成功', 'danger');
            }
        }
        if (readback) {
            // A fresh read after submission can also find that history was pruned
            // while disconnected. A buffered SSE frame can predate the submission.
            // Remote rows affected by a warning were retained above. Missing
            // submissions must settle as unknown so unrelated copies can proceed.
            for (const [key, old] of previous) {
                if (old.phase !== 'running' || jobs.has(key)) continue;
                invalidateDestination(old.destination || submittedJobs.get(key)?.destination, old);
                forget(key);
            }
            for (const [key, {destination}] of submittedJobs) {
                if (jobs.has(key)) continue;
                invalidateDestination(destination, {directory: true, target: destination.path});
                forget(key);
            }
        }
        if (detail && !jobs.has(detail.key)) detail = null;
        // 有任务结束，之前被它挡住的可以再交一次。
        if ([...previous].some(([key, job]) => job.phase === 'running' && jobs.get(key)?.phase !== 'running')) for (const row of queue) row.held = false;
        if (changed) drawJobs();
        toolbar();
        if (queue.length) pumpCopies();
    }
    function forget(key) {
        const mine = submittedJobs.get(key);
        submittedJobs.delete(key);
        if (mine) settle(mine.batch, 'other', '查不到「' + mine.name + '」的复制结果，打开目标文件夹看一下', 'warn');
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
            if (request === statusRequest) { statusError = error.message; drawJobs(); }
        } finally {
            if (request === statusRequest) nextStatus = Date.now() + (needsStatusRead || awaitingStatus() || runningCount ? 1600 : 8000);
        }
    }

    function keyboard(event) {
        if (ui('view').hidden || event.defaultPrevented || event.isComposing || document.querySelector('dialog[open]')) return;
        if (event.key === 'Escape' && ui('fx').hasAttribute('data-tree')) { openTree(false); event.preventDefault(); return; }
        if (!active || event.target.closest('input,textarea,select,[contenteditable="true"]')) return;
        // 焦点在导航或侧栏里时不抢快捷键。
        if (event.target === document.body || ui('view').contains(event.target)) shortcut(event, active);
    }

    function initialize() {
        ui('newTab').addEventListener('click', () => addTab());
        ui('tree').addEventListener('click', () => openTree(!ui('fx').hasAttribute('data-tree')));
        ui('mkdir').addEventListener('click', makeFolder);
        ui('copyBtn').addEventListener('click', copySelection);
        ui('pasteBtn').addEventListener('click', () => paste());
        ui('crossCopy').addEventListener('click', crossCopy);
        ui('clipboard').querySelector('button').addEventListener('click', () => { clipboard = null; toolbar(); });
        ui('sortBtn').addEventListener('click', sortMenu);
        ui('viewBtn').addEventListener('click', () => setView(active?.view === 'grid' ? 'list' : 'grid'));
        ui('splitBtn').addEventListener('click', toggleSplit);
        ui('limits').addEventListener('click', () => { const cloud = activeCloud(); if (cloud) editCloudPolicy(cloud.name); });
        ui('retry').addEventListener('click', () => loadSources(true));
        for (const [name, group, target] of [['pasteBtn', () => clipboard, () => active], ['crossCopy', selection, other]]) ui(name).addEventListener('contextmenu', event => {
            const from = group(), pane = target();
            if (!copyDestination(pane) || !canChooseExecutor(from, pane.location)) return;
            event.preventDefault();
            chooseExecutor(from, pane.location, ui(name));
        });
        ui('menu').addEventListener('keydown', menuKeys);
        document.addEventListener('pointerdown', event => {
            if (!event.target.closest('#storage-menu')) closeMenu();
            if (!event.target.closest('#storage-rail,#storage-tree')) openTree(false);
        });
        window.addEventListener('resize', closeMenu);
        window.addEventListener('blur', closeMenu);
        window.addEventListener('beforeunload', event => { if (queue.some(row => !row.error)) event.preventDefault(); });
        document.addEventListener('keydown', keyboard);
        watchDrag(ui('fx'));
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
        if (!source) { notify('这个位置现在用不了，请在左侧另选一个','warn'); syncTrail(true); return; }
        if(connection && source.connection!==connection){notify('这台设备的连接已经变化，请重新选择文件夹','warn');syncTrail(true);return;}
        if (source.object_storage) {
            navigate(active, defaultLocation(source), true, true);
            return;
        }
        if (source.kind !== 'remote' && collapsedRoots.delete(source.id)) renderRail();
        const target = nativePath || path == null ? path : wirePath(source, path);
        navigate(active,{...defaultLocation(source),path:target==null?source.path:target,...(nativePath?{native_path:true}:{})}, true, true);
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
                toolbar();
            }
        },
        // 地址变化时调用。浏览器的后退和前进对应这一栏自己的历史，不另加一条。
        visit([id = '', path = ''] = []) {
            if (!id) return;
            const key = id === 'local' || id.includes('/') ? id : 'peer/' + id, source = loadedSources && active && sources.find(item => item.id === key);
            const target = source && {...defaultLocation(source), ...(source.object_storage || !path ? {} : {path: wirePath(source, path)})};
            if (target && same(target, active.location)) return;
            const offset = target && [-1, 1].find(n => same(active.history[active.index + n], target));
            if (offset) step(active, offset, true);
            else openStorageLocation(key, path || undefined);
        },
        // 中控栏用一句话说明用户正在看什么。
        where() {
            if (!active) return '';
            const names = picked(active).map(entry => entry.name);
            return placeText(active) + (names.length ? '，选中 ' + (names.length > 3 ? names.slice(0, 3).join('、') + ' 等 ' + names.length + ' 项' : names.join('、')) : '');
        },
        openActivity,
        drawActivity() { if (activity) drawJobs(); },
        queued: () => queue.filter(row => !row.error).length,
        show() {
            if (!started) { started = true; initialize(); }
            if (Date.now() >= nextStatus) refreshStatus();
            pumpWarm();
        }
    };
})();

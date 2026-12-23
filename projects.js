'use strict';

const projectView = (() => {
    const field = id => document.getElementById(id);
    const picker = () => field('project-picker');
    let scope, preferences, catalog, pending, nextRead = 0, readVersion = 0, readStamp;
    let editing, initialized = false, catalogStamp = '', pageStamp = '';
    const project = () => catalog?.projects.find(p => p.id === preferences?.selected);
    const device = id => catalog?.devices.find(d => d.device_id === id);
    const source = id => snapshot.storage_devices?.find(s => s.id === (id === catalog.local_device_id ? 'local' : 'peer/' + id));
    const sameMember = (a,b) => !!a && !!b && a.member === b.member && a.incarnation === b.incarnation;
    function currentScope() {
        const local = snapshot?.mesh?.members?.find(member => member.local);
        return snapshot?.mesh?.domain && local ? [snapshot.mesh.domain,local.member,local.incarnation].join('/') : null;
    }
    const prefsKey = () => 'wevia.projects.' + scope;

    function save() {
        try { localStorage.setItem(prefsKey(), JSON.stringify(preferences)); } catch {}
    }

    const context = () => project() ? '项目「' + project().name + '」' : '';

    function select(id, replace = false) {
        if (id && preferences) preferences.selected = id;
        save();
        if (id) trail(PROJECTS, [id], replace);
        renderPage();
    }

    // 每个操作都绑定当时显示的成员身份和设备连接。
    function bind(owner) {
        if (!owner || !catalog) return null;
        const entry = source(owner.device_id);
        const actual = snapshot.mesh?.members?.find(m => m.endpoint === owner?.device_id);
        const current = device(owner?.device_id);
        if (!entry || !actual || !sameMember(actual, owner) || !sameMember(current, owner) ||
                !current.available || owner.active === false || !owner.available ||
                (entry.kind === 'peer' && !entry.connection)) return null;
        return {owner, id:entry.id === 'local' ? LOCAL : owner.device_id, source:entry.id,
            connection:entry.connection, platform:entry.platform, start:entry.path};
    }

    function checked(target) {
        if (target?.pickerSource) {
            const source=snapshot.storage_devices?.find(s=>s.id===target.source);
            if (!source || source.connection!==target.connection || currentScope()!==scope)
                throw Error('这个目录所在的设备已经变化，请重新选择。');
            return target;
        }
        const current = target && bind(target.owner);
        if (!current || current.connection !== target.connection || currentScope() !== scope)
            throw Error('设备的连接或成员身份已经变化，请重新选择。');
        return target;
    }

    function available(d) {
        return !!bind(d);
    }

    function resetDomain() {
        if (currentScope() === scope && preferences) return;
        scope = currentScope();
        readVersion++;
        catalog = pending = null;
        field('project-refresh').disabled = false;
        catalogStamp = pageStamp = ''; nextRead = 0; readStamp = undefined;
        if (picker().open) picker().close();
        field('project-filter').value = '';
        editing = null;
        try { preferences = JSON.parse(localStorage.getItem(prefsKey())); } catch { preferences = null; }
        if (!preferences || typeof preferences !== 'object') preferences = {};
        show('project-error', '');
        renderPage();
    }

    function closeChanged(dialog, message) {
        dialog.close();
        show('project-error',message);
    }

    function reconcileDialogs() {
        const changed = '项目、目录或设备已经变化，请重新选择。';
        if (editing) {
            const e = editing;
            const p = catalog.projects.find(item=>item.id===e.p?.id);
            const d = p?.directories.find(item=>item.id===e.dir?.id);
            if ((e.p && !p) || (e.dir && !e.saving && (!sameMember(d,e.dir) || d.path!==e.dir.path)) ||
                    (e.target && !e.choose && !bind(e.target.owner))) {
                editing=null;
                closeChanged(picker(),changed);
            }
        }
    }

    function listStamp() {
        return JSON.stringify([snapshot.mesh?.projects_revision,
            snapshot.mesh?.members?.map(m=>[m.endpoint,m.member,m.incarnation,m.name]),
            snapshot.storage_devices?.map(s=>[s.id,s.connection,s.status,s.platform,s.name]),
            snapshot.peers?.map(p=>[p.endpoint,p.mesh_member,p.mesh_incarnation,
                p.result?.node?.endpoint,p.last_node?.name,p.last_node?.platform]),
            snapshot.local?.name]);
    }

    async function reload(force = false) {
        const stamp = listStamp();
        if (!scope || (!force && (pending || (stamp === readStamp && Date.now() < nextRead)))) return pending;
        const ticket = ++readVersion;
        readStamp = stamp;
        // 推送会带来项目版本和设备变化。这里只留一个较慢的兜底，用来发现本机目录
        // 是否还在、织域重启，以及不上报版本号的旧设备。
        nextRead = Date.now() + (Number.isSafeInteger(snapshot.mesh?.projects_revision) ? 30000 : 6000);
        // 自动读取时按钮仍能点，手动读取会取代还没回来的那次。
        field('project-refresh').disabled = force;
        try {
            pending = api({action:'project-list'});
            const value = await pending;
            if (ticket !== readVersion || currentScope() !== scope) return;
            const signature = JSON.stringify(value);
            if (signature !== catalogStamp) pageStamp = '';
            catalogStamp = signature;
            catalog = value;
            if (!project()) {
                preferences.selected = value.projects[0]?.id || '';
                save();
            }
            show('project-error', '');
            reconcileDialogs();
            renderPage();
            readHistory(force);
        } catch (e) {
            if (ticket === readVersion) {
                nextRead = Date.now() + 6000;
                show('project-error', e.message);
            }
        } finally {
            if (ticket === readVersion) {
                pending = null;
                field('project-refresh').disabled = false;
            }
        }
    }

    function openDirectory(dir, terminal) {
        try {
            const target = checked(bind(dir));
            if (!terminal) return openDeviceStorage(target.id, dir.path, target.connection, true);
            const peer = target.id === LOCAL ? {endpoint:LOCAL, name:snapshot.local.name} : findPeer(target.id);
            if (!peer) throw Error('终端连接不可用。');
            openTab('sessions', peer);
            newTerminalSession({kind:'sessions',endpoint:target.id}, dir.path, target.connection);
        } catch (e) { show('project-error', e.message); }
    }

    async function mutate(payload) {
        const domain = scope;
        if (!domain || domain !== currentScope()) throw Error('本机织域身份已变化，请重新打开项目。');
        const value = await api({...payload,local_incarnation:snapshot.mesh.members.find(m=>m.local).incarnation});
        if (domain === currentScope()) {
            if (payload.action === 'project-create') preferences.selected = value.project_id;
            save();
            await reload(true);
        }
    }

    async function editName(p) {
        const domain = scope;
        const name = await WeviarUI.ask({title:'重命名项目', label:'名称', value:p.name, confirmLabel:'重命名'});
        if (name && name !== p.name && domain === currentScope() && project()?.id === p.id)
            mutate({action:'project-rename',project_id:p.id,name}).catch(e => show('project-error', e.message));
    }

    async function removeRecord(p, dir) {
        const domain = scope;
        const confirmed = await window.WeviarUI.confirm({
            title: dir ? '移除目录' : '删除项目',
            description: dir ? '从项目「' + p.name + '」移除 ' + (dir.device_name || '') + ' 上的 ' + dir.path + '？' : '删除项目「' + p.name + '」和它的目录登记？',
            impact: '只移除登记，设备上的文件和会话都保留。',
            confirmLabel: dir ? '移除目录' : '删除项目'
        });
        if (!confirmed) return;
        const current = project(), selected = dir && current?.directories.find(d => d.id === dir.id);
        if (domain !== currentScope() || current?.id !== p.id ||
                (dir && (current.directories.length <= 1 || !sameMember(dir, selected) || dir.path !== selected.path))) {
            show('project-error','登记已经变化，请重新选择。');
            return;
        }
        try {
            await mutate({action:dir?'project-directory-remove':'project-remove',project_id:p.id,directory_id:dir?.id});
            window.WeviarUI.toast(dir ? '已移除目录' : '已删除项目');
        } catch (e) { show('project-error', e.message); }
    }

    function groupedDirectories(p) {
        const groups = new Map();
        for (const d of p.directories) {
            // 设备退出后重新加入，会以两个身份出现。
            const key = [d.device_id,d.member,d.incarnation].join('/');
            if (!groups.has(key)) groups.set(key, []);
            groups.get(key).push(d);
        }
        return [...groups.values()];
    }

    function groupOnline(d) {
        return d.active !== false && sameMember(device(d.device_id), d) && available(device(d.device_id));
    }

    /* 目录。每一行就是一个可以工作的地方，常用的放在行里，其余收进「更多」。 */
    const moreMenu = (label, ...items) => {
        const menu = el('div', 'menu', ...items), summary = el('summary', 'btn plain icon', WeviarUI.icon('more'));
        summary.setAttribute('aria-label', label);
        return el('details', 'more', summary, menu);
    };
    function renderDirectories(p, groups) {
        return groups.flat().map(d => {
            const current = device(d.device_id), active = sameMember(current, d) && d.active !== false, online = groupOnline(d), usable = available(d);
            const id = d.device_id === catalog.local_device_id ? LOCAL : d.device_id;
            const peer = id === LOCAL ? snapshot.local : findPeer(id)?.result?.node;
            const path = create('span', d.path, 'mono cut');
            path.title = d.path;
            const files = btn('浏览文件', () => openDirectory(d, false), 'plain'), terminal = button('打开终端', () => openDirectory(d, true));
            const session = button('在这里新建会话', () => newSession(d)), remove = button('移除目录', () => removeRecord(p, d));
            files.disabled = !usable;
            terminal.disabled = !usable || !peer?.capabilities?.includes('terminal.sessions') || !!operation;
            session.disabled = !usable || !agentProviders(agentTarget(id)).length;
            remove.disabled = p.directories.length === 1;
            if (remove.disabled) remove.title = '项目至少要有一个目录';
            const state = !active ? WeviarUI.state('原来的成员已离开', 'warn') : !online ? WeviarUI.state('离线') : !d.available ? WeviarUI.state('目录不可用', 'warn') : null;
            const row = el('div', 'row project-dir', el('span', 'project-dev', WeviarUI.dev(colorKey(id), d.device_name || deviceName(id))), el('span', 'grow cut', path), state, files,
                moreMenu(d.path + ' 的更多操作', session, terminal, button('复制路径', () => copyValue(d.path)), button('修改目录', () => openPicker(p, d)), remove));
            row.dataset.directory = d.id;
            return row;
        });
    }
    function newSession(dir) {
        try {
            const target = checked(bind(dir)), group = agentGroup(project(), target.id === LOCAL ? LOCAL : target.id);
            openProjectChat(target, undefined, {...group, project: group.directories.find(row => row.project.directory_id === dir.id).project});
        } catch (error) { show('project-error', error.message); }
    }

    /* 项目里的会话。每台设备的每个 Agent 各读一次，先回来的先显示。 */
    let history = {project: '', rows: [], pending: 0, failed: []};
    function readHistory(force = false) {
        const p = project();
        if (!p || layout.active !== PROJECTS) return;
        const same = history.project === p.id, reads = [], group = agentGroup(p, LOCAL), request = {project: p.id, rows: same ? history.rows : [], pending: 0, failed: [], fresh: new Map(), at: Date.now()};
        if (same && !force && (history.pending || Date.now() - history.at < 15000)) return;
        history = request;
        const valid = () => history === request && project()?.id === p.id;
        for (const deviceId of new Set(group.directories.map(dir => dir.deviceId))) {
            const dirs = group.directories.filter(dir => dir.deviceId === deviceId && dir.target), target = deviceId === LOCAL || devices.has(deviceId) ? agentTarget(deviceId) : null;
            if (!dirs.length || !target?.caps.includes('project.agent.mcp.v1')) continue;
            for (const [provider, label] of agentProviders(target)) reads.push(async () => {
                try {
                    checkedRoot(dirs[0]);
                    const result = await projectHistory(target, p.id, provider, force);
                    if (!valid()) return;
                    checkedRoot(dirs[0]);
                    request.fresh.set(deviceId + provider, result.sessions.flatMap(session => {
                        // 登记的目录换过路径后，旧路径里的会话不再算这个项目的。
                        const root = dirs.find(dir => dir.project.directory_id === session.main_directory && dir.project.working_directory === session.path), id = provider === 'claude' ? session.id : session.native_session_id;
                        return root && id ? [{id, session, root, provider, label, deviceId, group, title: session.label && session.label !== id ? session.label : folderName(session.path) + ' 里的会话', time: Date.parse(session.updated_at || session.created_at) || (session.updated_at || 0) * 1000}] : [];
                    }));
                } catch (error) { request.failed.push(deviceName(deviceId) + ' 的 ' + label); }
            });
        }
        request.pending = reads.length;
        const update = () => {
            if (!valid()) return;
            if (request.fresh.size || !request.pending) request.rows = [...request.fresh.values()].flat().sort((a, b) => b.time - a.time || a.id.localeCompare(b.id));
            renderHistory();
        };
        update();
        for (const read of reads) read().finally(() => { request.pending--; update(); });
    }
    function renderHistory() {
        const {rows, pending, failed} = history;
        updateList('project-sessions', rows.map(row => [row.id, row.title, row.label, row.deviceId, deviceName(row.deviceId), row.time && WeviarUI.when(row.time), row.session.phase]), () => rows.map(row => {
            const state = sessionState({id: row.id, phase: row.session.phase}), item = link('#/sessions/' + [row.deviceId, row.provider, row.id].map(encodeURIComponent).join('/'), 'row',
                create('span', row.title, 'grow cut'), create('span', row.label, 'sub'), WeviarUI.dev(colorKey(row.deviceId), deviceName(row.deviceId)), state ? WeviarUI.state(...state) : create('span', row.time ? WeviarUI.when(row.time) : '', 'meta project-when'));
            item.dataset.key = row.id;
            item.addEventListener('click', event => {
                if (event.ctrlKey || event.metaKey || event.shiftKey) return;
                event.preventDefault();
                try { openProjectChat(checkedRoot(row.root), row.provider, {...row.group, project: row.root.project}, row.session); }
                catch (error) { show('project-error', error.message); }
            });
            return item;
        }));
        show('project-sessions-note', [pending ? '正在读取…' : '', failed.length ? '没有读到 ' + failed.join('、') + '。' : '', !pending && !failed.length && !rows.length ? '还没有会话。新建一个，它会记在这个项目里。' : ''].filter(Boolean).join(''));
    }

    function renderProjectList() {
        const term = field('project-filter').value.trim().toLocaleLowerCase();
        const projects = (catalog?.projects || []).filter(row => row.name.toLocaleLowerCase().includes(term));
        field('project-list').replaceChildren(...(term && !projects.length ? [create('p', '没有匹配的项目。', 'sub project-none')] : projects.map(p => {
            const ids = [...new Set(p.directories.map(d => d.device_id))];
            const item = link('#/projects/' + encodeURIComponent(p.id), 'item', create('i'), el('span', 'cut', create('b', p.name), create('br'), create('span', ids.length + ' 台设备，' + p.directories.length + ' 个目录', 'meta')));
            setCurrent(item, p.id === preferences.selected);
            item.title = p.name;
            return item;
        })));
    }

    function renderPage() {
        if (layout.active!==PROJECTS || !initialized) return;
        const p = project(), mesh = snapshot?.mesh;
        // 新建、删除或换了织域后，地址跟着实际显示的项目走。
        if (p && trails[PROJECTS]?.[0] !== p.id) trail(PROJECTS, [p.id], true);
        const stamp = JSON.stringify([preferences.selected, listStamp(), mesh?.error, snapshot?.local?.capabilities, snapshot?.peers?.map(r=>r.result?.node?.capabilities), !!operation, scope && !catalog]);
        if (stamp === pageStamp) return;
        pageStamp = stamp;
        renderProjectList();
        const usable = Boolean(catalog?.devices.some(available));
        for (const id of ['project-create','project-empty-create','project-add']) field(id).disabled = !usable;
        field('project-filter').hidden = (catalog?.projects.length || 0) < 8 && !field('project-filter').value;
        field('project-detail').hidden = !p;
        field('project-empty').hidden = !!p || (!!scope && !catalog);
        field('project-empty-create').hidden = !scope;
        field('project-empty-mesh').hidden = !!scope;
        setText('project-empty-title', scope ? '还没有项目' : '先加入织域');
        setText('project-empty-hint', scope ? '项目把几台设备上的目录放在一起，会话也按项目归类。先选第一个目录，之后可以再加其他设备上的。' : '加入或创建织域后，就能把各台设备上的目录放进同一个项目。');
        show('project-summary', p && !p.directories.length ? '目录已经全部移除，请添加一个目录。' : scope && !catalog ? '正在读取项目…' : '');
        if (!p) return;
        setText('project-title', p.name);
        field('project-session').disabled = !p.directories.some(d => available(d) && agentProviders(agentTarget(d.device_id === catalog.local_device_id ? LOCAL : d.device_id)).length);
        field('project-directories').replaceChildren(...renderDirectories(p, groupedDirectories(p)));
        readHistory();
        renderHistory();
    }

    function options(select, rows, selected) {
        select.replaceChildren(...rows.map(([value,label,disabled])=>{
            const o=create('option',label); o.value=value; o.disabled=!!disabled; return o;
        }));
        const enabled = rows.filter(r=>!r[2]);
        select.value = enabled.some(r=>r[0]===selected) ? selected : enabled[0]?.[0] || '';
    }

    function deviceOptions(select, selected) {
        options(select,catalog.devices.map(d=>[d.device_id,d.device_name + (d.device_id===catalog.local_device_id?'（本机）':'')
            + (available(d)?'':'（现在用不了）'),!available(d)]),selected);
    }

    function pickerState() {
        const e = editing;
        const ready = e && !e.reading && !e.saving && !!e.page && (e.page.native_path || e.page.path) === field('picker-path').value;
        field('picker-confirm').disabled = !ready || !e.page.native_path ||
            (!e.choose && !e.p && !field('picker-name').value.trim());
        field('picker-up').disabled = !ready || e.page.parent === e.page.path;
        field('picker-mkdir').disabled = !ready || !e.page.native_path;
        field('picker-more').hidden = !ready || !e.page.next;
        field('picker-device').disabled = !!e?.choose || !!e?.saving;
        field('picker-close').disabled = !!e?.saving;
        field('picker-jump').inert = field('picker-folders').inert = !!e?.saving;
    }

    function renderPickerFolders(page, append, previewOnly = false) {
        const folders = field('picker-folders');
        if (!append) folders.replaceChildren();
        for (const row of page.entries.filter(row => row.directory && !row.path_error)) {
            const b = button('', () => browse(row.path), 'opt picker-folder');
            b.append(WeviarUI.icon('folder'), create('span', row.name, 'grow cut'));
            b.title = row.name;
            b.disabled = previewOnly;
            const target = editing?.target;
            if (target && !previewOnly) storageView.hintProjectDirectory(b, {
                source:target.source, connection:target.connection, path:row.path
            });
            folders.append(b);
        }
        if (!folders.children.length && !page.next)
            folders.append(create('p', '没有子文件夹。', 'sub picker-none'));
    }

    async function browse(path, append = false, nativeInput = false) {
        const e = editing;
        if (!e || e.saving) return;
        const ticket = ++e.version, target=e.target;
        e.reading=true;
        if (!append) {
            e.page=null;
            field('picker-path').value=path ?? '';
            field('picker-folders').replaceChildren(create('p','正在读取…','sub picker-none'));
        }
        field('picker-error').textContent='';
        pickerState();
        try {
            checked(target);
            const location={source:target.source,connection:target.connection,path,...(nativeInput?{native_path:true}:{})};
            e.location=location;
            const {preview, response} = storageView.projectDirectory(location, append ? e.page.next : null,
                () => editing===e && e.version===ticket && picker().open);
            // 按系统路径打开时，预览可能来自旧的位置。核对完成前，里面的子文件夹不能点。
            if (!append && preview) renderPickerFolders(preview, false, nativeInput);
            const page = await response;
            if (editing!==e || e.version!==ticket) return;
            checked(target);
            if (target.connection && page.connection!==target.connection) throw Error('设备的连接已经变化，请重新浏览。');
            renderPickerFolders(page, append);
            e.page=page;
            e.location={source:target.source,connection:target.connection,path:page.path};
            field('picker-path').value=page.native_path || page.path;
            if (!page.native_path) field('picker-error').textContent='这一层不是实际的文件夹，请再往里选。';
        } catch (error) {
            if (editing===e && e.version===ticket) {
                field('picker-error').textContent=error.message;
                if (!append) field('picker-folders').replaceChildren();
            }
        } finally {
            if (editing===e && e.version===ticket) { e.reading=false; pickerState(); }
        }
    }

    function pickDevice(path) {
        const e=editing;
        e.target=bind(device(field('picker-device').value));
        browse(path ?? e.target?.start ?? '',false,!!path || e.target?.id===LOCAL);
    }

    function openPicker(p, dir, preferredDevice, choose, target) {
        const initial = dir && available(dir) ? dir : null;
        editing={p,dir,version:0,choose};
        field('picker-title').textContent=choose?'选择目录':!p?'新建项目':dir?'修改目录':'添加目录';
        field('picker-confirm').textContent=choose?'使用这个目录':!p?'新建项目':dir?'保存目录':'添加目录';
        field('picker-name-label').hidden=!!p || !!choose;
        field('picker-name').value='';
        if (choose) {
            editing.target=target;
            options(field('picker-device'),[[target.id,target.name]],target.id);
            picker().showModal();
            browse(target.start || '',false,target.id===LOCAL);
            return;
        }
        deviceOptions(field('picker-device'),initial?.device_id || preferredDevice || catalog.local_device_id);
        if (dir && !initial) {
            const select=field('picker-device');
            const empty=create('option','选择新目录所在的设备');
            empty.value=''; empty.disabled=true; select.prepend(empty); select.value='';
        }
        picker().showModal();
        if (!dir || initial) pickDevice(initial?.path);
        else {
            field('picker-path').value='';
            field('picker-folders').replaceChildren();
            field('picker-error').textContent='原来的目录已经用不了，请选择设备和新的目录。';
            pickerState();
        }
    }

    async function mkdir() {
        const e=editing;
        if (!e || field('picker-mkdir').disabled) return;
        const path = e.page.path, target = e.target;
        const name = await WeviarUI.ask({title:'新建文件夹', label:'名称', confirmLabel:'新建文件夹'});
        if (!name || e !== editing || e.target !== target || e.page?.path !== path || field('picker-mkdir').disabled) return;
        e.saving=true; pickerState();
        try {
            const t=checked(e.target);
            const parent={source:t.source,connection:t.connection,path:e.page.path};
            const result=await api({action:'storage-mkdir',location:parent,name});
            storageView.folderCreated(parent);
            if (e!==editing) return;
            checked(t);
            e.saving=false;
            await browse(result.location.path);
        } catch (err) { if (editing===e) field('picker-error').textContent=err.message; }
        finally { if (editing===e) { e.saving=false; pickerState(); } }
    }

    async function register() {
        const e=editing;
        if (!e || field('picker-confirm').disabled) return;
        e.saving=true; pickerState();
        try {
            const t=checked(e.target), owner=t.owner;
            if (e.choose) {
                e.choose(e.page.native_path);
                editing=null;
                picker().close();
                return;
            }
            const payload={action:!e.p?'project-create':e.dir?'project-directory-update':'project-directory-add',
                project_id:e.p?.id,directory_id:e.dir?.id,device_id:owner.device_id,member:owner.member,
                incarnation:owner.incarnation,path:e.page.native_path,name:e.p?undefined:field('picker-name').value.trim()};
            if (!e.dir) payload.request_id = requestId(e, JSON.stringify(payload), 16);
            await mutate(payload);
            if (e!==editing) return;
            editing=null;
            picker().close();
        } catch (err) { if (editing===e) field('picker-error').textContent=err.message; }
        finally { if (editing===e) { e.saving=false; pickerState(); } }
    }

    function requestId(operation, signature, bytes) {
        if (operation.signature !== signature) {
            operation.signature = signature;
            operation.requestId = Array.from(crypto.getRandomValues(new Uint8Array(bytes)), b=>b.toString(16).padStart(2,'0')).join('');
        }
        return operation.requestId;
    }

    function init() {
        const on=(id,event,fn)=>field(id).addEventListener(event,fn);
        on('project-refresh','click',()=>reload(true));
        for (const id of ['project-create','project-empty-create']) on(id,'click',()=>openPicker(null));
        on('project-filter','input',renderProjectList);
        on('project-empty-mesh','click',()=>visit('#/settings/members'));
        on('project-session','click',()=>{
            // 默认用本机上的目录，本机没有时用第一个可用的。
            const dirs=project().directories.filter(d=>available(d)&&agentProviders(agentTarget(d.device_id===catalog.local_device_id?LOCAL:d.device_id)).length);
            const dir=dirs.find(d=>d.device_id===catalog.local_device_id)||dirs[0];
            if (dir) newSession(dir);
        });
        on('project-add','click',()=>openPicker(project()));
        on('project-rename','click',()=>editName(project()));
        on('project-remove','click',()=>removeRecord(project()));
        on('picker-device','change',()=>pickDevice());
        on('picker-name','input',pickerState);
        on('picker-path','input',()=>{
            if (editing) {
                editing.version++; editing.reading=false;
                editing.page=null; editing.location=null;
            }
            pickerState();
        });
        on('picker-jump','submit',e=>{
            e.preventDefault();
            const path=field('picker-path').value;
            const virtualRoot=editing?.target?.platform==='windows' && editing.target.id!==LOCAL && path==='/';
            browse(path,false,!virtualRoot);
        });
        on('picker-more','click',()=>browse(editing.page.path,true));
        on('picker-up','click',()=>browse(editing.page.parent));
        on('picker-mkdir','click',mkdir);
        on('picker-confirm','click',register);
        on('picker-close','click',()=>picker().close());
        on('project-picker','cancel',event=>{if(editing?.saving) event.preventDefault();});
        on('project-picker','close',()=>{if(!picker().open) editing=null;});
        document.addEventListener('wevia-directory-invalidated',event=>{
            const e=editing, location=e?.location;
            if (!picker().open || !location || !event.detail(location)) return;
            // 按选中的系统目录重新核对。改过配置后，旧的显示路径可能指向别处。
            const retry=e.page?.native_path ?
                {...location,path:e.page.native_path,native_path:true} : location;
            const ticket=++e.version;
            e.page=null; e.location=null; e.reading=false;
            field('picker-folders').replaceChildren();
            field('picker-error').textContent='目录内容有变化，正在重新核对。';
            pickerState();
            // 在这里新建文件夹后会自动进入它。其他变化要重新读取当前目录，
            // 不能让迟到的旧结果重新允许登记。
            if (!e.saving) queueMicrotask(()=>{
                if (editing===e && e.version===ticket && picker().open)
                    browse(retry.path,false,!!retry.native_path);
            });
        });
        document.addEventListener('wevia-connections-invalidated',event=>{
            const message='设备的连接已经变化，请重新选择。';
            if (editing?.target && event.detail.has(editing.target.id)) { editing=null; closeChanged(picker(),message); }
            history={project:'',rows:[],pending:0,failed:[]};
        });
        initialized=true;
    }

    async function agentDirectories(target, current, choose, force=false) {
        if (!initialized) init();
        resetDomain();
        if (choose) {
            const id=target.local ? LOCAL : 'peer/'+target.device;
            const entry=snapshot.storage_devices?.find(s=>s.id===id);
            if (!entry || (!target.local && (!entry.connection || entry.connection!==target.connection)))
                throw Error('现在浏览不了 '+target.name+' 的文件夹，请检查连接。');
            if (!picker().open && current()) openPicker(null,null,null,choose,{
                pickerSource:true,id:target.device,name:target.name,source:id,connection:entry.connection,
                platform:entry.platform,start:entry.path});
            return;
        }
        if (!scope) throw Error('请先加入织域。');
        await reload(force);
        if (!current()) return [];
        if (!catalog) throw Error(field('project-error').textContent || '没有读到项目列表。');
        return catalog.projects.map(p=>agentGroup(p,target.device));
    }
    function agentGroup(p,preferred){
            const directories=p.directories.map(d=>{
                const t=bind(d);
                const deviceId=d.device_id===catalog.local_device_id?LOCAL:d.device_id;
                return {deviceId,label:device(d.device_id)?.device_name||d.device_name||deviceId,
                    target:t,project:{project_id:p.id,directory_id:d.id,working_directory:d.path,
                        member:d.member,incarnation:d.incarnation}};
            });
            directories.sort((a,b)=>Number(b.deviceId===preferred)-Number(a.deviceId===preferred));
            return {name:p.name,directories};
    }

    function checkedRoot(root){
        const ref=root.project;
        const owner=catalog?.projects.find(p=>p.id===ref.project_id)?.directories.find(d=>d.id===ref.directory_id);
        if(!owner || owner.path!==ref.working_directory || owner.device_id!==root.target.owner.device_id ||
            !sameMember(owner,root.target.owner) || !available(owner))throw Error('项目目录已经变化，请重新选择。');
        return checked(root.target);
    }

    return {context, agentDirectories, checkedRoot, show() {
        if (!initialized) init();
        resetDomain();
        renderPage();
        reload();
        readHistory();
    }, visit([id]) {
        if (!initialized) init();
        resetDomain();
        if (id && preferences && preferences.selected !== id) { preferences.selected = id; save(); show('project-error', ''); }
        renderPage();
    }};
})();

'use strict';

const projectView = (() => {
    const field = id => document.getElementById(id);
    const picker = () => field('project-picker');
    let scope, preferences, catalog, pending, nextRead = 0, readVersion = 0, readStamp;
    let editing, launching, initialized = false, catalogStamp = '', pageStamp = '';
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

    function context() {
        const selected = project();
        return selected ? '项目 · '+selected.name : '项目空间';
    }

    function select(id) {
        preferences.selected = id;
        save();
        renderPage();
    }

    // Each action captures both the mesh enrollment and the paired connection it showed.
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
                throw Error('目录所在设备已变化，请重新选择。');
            return target;
        }
        const current = target && bind(target.owner);
        if (!current || current.connection !== target.connection || currentScope() !== scope)
            throw Error('设备连接或成员身份已变更，请重新选择。');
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
        if (field('project-name-dialog').open) field('project-name-dialog').close();
        field('project-filter').value = '';
        editing = launching = null;
        try { preferences = JSON.parse(localStorage.getItem(prefsKey())); } catch { preferences = null; }
        if (!preferences || typeof preferences !== 'object') preferences = {};
        if (!preferences.agent || typeof preferences.agent !== 'object') preferences.agent = {};
        show('project-error', '');
        renderPage();
    }

    function closeChanged(dialog, message) {
        dialog.close();
        show('project-error',message);
    }

    function reconcileDialogs() {
        const changed = '项目、目录或设备已变更，请重新选择。';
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
        // The shared panel stream publishes the project revision and device
        // changes. Keep a slower fallback for local filesystem availability,
        // a node restart, or older nodes without the revision field.
        nextRead = Date.now() + (Number.isSafeInteger(snapshot.mesh?.projects_revision) ? 30000 : 6000);
        field('project-refresh').disabled = true;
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
            if (force && launching && !launching.reading && !launching.saving && launching.target) readSessions(true);
        } catch (e) {
            if (ticket === readVersion) {
                nextRead = Date.now() + 6000;
                show('project-error', e.message);
                if (!catalog) field('project-summary').textContent = '项目列表暂不可用。';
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

    function askName(title, label, initial = '') {
        const dialog = field('project-name-dialog'), input = field('project-name-value');
        field('project-name-title').textContent = title;
        field('project-name-label').textContent = label;
        input.value = initial;
        dialog.returnValue = '';
        return new Promise(resolve => {
            const form = dialog.querySelector('form');
            const finish = () => {
                if (dialog.open) return;
                form.removeEventListener('submit', submit);
                dialog.removeEventListener('close', finish);
                resolve(dialog.returnValue === 'save' ? input.value.trim() : '');
            };
            const submit = event => {
                event.preventDefault();
                dialog.close('save');
                finish();
            };
            form.addEventListener('submit', submit);
            dialog.addEventListener('close', finish);
            dialog.showModal();
            input.select();
        });
    }

    async function editName(p) {
        const domain = scope;
        const name = await askName('重命名项目', '项目名称', p.name);
        if (name && name !== p.name && domain === currentScope() && project()?.id === p.id)
            mutate({action:'project-rename',project_id:p.id,name}).catch(e => show('project-error', e.message));
    }

    async function removeRecord(p, dir) {
        const domain = scope;
        const confirmed = await window.WeviarUI.confirm({
            title: dir ? '移除项目目录？' : '删除项目「' + p.name + '」？',
            description: dir ? '从「' + p.name + '」移除这条登记。' : '从织域移除此项目及其全部目录登记。',
            impact: (dir ? dir.path + '。' : '') + '设备上的文件将保留。',
            confirmLabel: dir ? '移除登记' : '删除项目'
        });
        if (!confirmed) return;
        const current = project(), selected = dir && current?.directories.find(d => d.id === dir.id);
        if (domain !== currentScope() || current?.id !== p.id ||
                (dir && (current.directories.length <= 1 || !sameMember(dir, selected) || dir.path !== selected.path))) {
            show('project-error','登记已变化，请重新选择。');
            return;
        }
        try {
            await mutate({action:dir?'project-directory-remove':'project-remove',project_id:p.id,directory_id:dir?.id});
            window.WeviarUI.toast(dir ? '已移除目录登记。' : '已删除项目。');
        } catch (e) { show('project-error', e.message); }
    }

    function groupedDirectories(p) {
        const groups = new Map();
        for (const d of p.directories) {
            // A device can appear twice if it left and enrolled again.
            const key = [d.device_id,d.member,d.incarnation].join('/');
            if (!groups.has(key)) groups.set(key, []);
            groups.get(key).push(d);
        }
        return [...groups.values()];
    }

    function groupOnline(d) {
        return d.active !== false && sameMember(device(d.device_id), d) && available(device(d.device_id));
    }

    function deviceRoute(id) {
        return id === catalog.local_device_id ? '本机回环' : route(findPeer(id)?.result?.route);
    }

    function renderDirectories(p, groups) {
        return groups.map(dirs => {
            const first = dirs[0], current = device(first.device_id);
            const active = sameMember(current, first) && first.active !== false, online = groupOnline(first);
            const label = active ? (online ? '在线' : '离线') : '原成员已离开';
            const name = create('strong', first.device_name || first.device_id);
            name.title = first.device_id;
            const metadata = active ? [platform(current.platform || source(first.device_id)?.platform), online && deviceRoute(first.device_id)].filter(Boolean).join(' · ') : '';
            const add = button('＋ 添加目录', () => openPicker(p, null, first.device_id), 'ghost');
            add.disabled = !online;
            const head = el('header','project-device-head',consoleIcon('computer'),name,small(metadata),
                statusText(label, online?'good':'error'),add);
            const rows = dirs.map(d => {
                const open = button('存储', () => openDirectory(d, false));
                const terminal = button('终端', () => openDirectory(d, true));
                open.disabled = terminal.disabled = !available(d);
                const peer = d.device_id === catalog.local_device_id ? snapshot.local : findPeer(d.device_id)?.result?.node;
                terminal.disabled ||= !peer?.capabilities?.includes('terminal.sessions') || !!operation;
                const text = create('span', d.path, 'mono project-path');
                text.title = d.path;
                const copy = toolButton('', 'copy', () => copyValue(d.path), 'ghost project-copy');
                copy.title = '复制路径';
                copy.setAttribute('aria-label', copy.title);
                const path = el('div','project-directory-path',el('div','project-directory-line',text,copy));
                if (online && !d.available) path.append(statusText('路径不可用','error'));
                const remove=button('移除',()=>removeRecord(p,d),'ghost project-remove-directory');
                remove.disabled=p.directories.length===1;
                if (remove.disabled) remove.title='项目至少需要保留一个目录。';
                return el('div','project-directory-row',path,el('div','actions',open,terminal,button('修改',()=>openPicker(p,d),'ghost'),remove));
            });
            return el('section','panel project-device-card',head,...rows);
        });
    }

    function renderProjectList() {
        const term = field('project-filter').value.trim().toLocaleLowerCase();
        const projects = (catalog?.projects || []).filter(row => row.name.toLocaleLowerCase().includes(term));
        field('project-count').textContent = String(projects.length);
        const rows = projects.map(p => {
            const groups = groupedDirectories(p), online = groups.some(dirs => groupOnline(dirs[0]));
            const b = button('',()=>select(p.id),'project-rail-item');
            const dot = el('span','indicator');
            dot.dataset.tone = online ? 'good' : 'error';
            dot.setAttribute('aria-label', online ? '有在线设备' : '无在线设备');
            b.append(el('span','project-rail-label',txt(p.name),dot),small(groups.length+' 台设备 · '+p.directories.length+' 个目录'));
            b.setAttribute('aria-current', String(p.id === preferences.selected));
            b.title = p.name;
            return b;
        });
        if (term && !rows.length) rows.push(create('p','没有匹配的项目。','quiet'));
        field('project-list').replaceChildren(...rows);
    }

    function renderPage() {
        if (layout.active!==PROJECTS) return;
        const p = project(), mesh = snapshot?.mesh;
        const stamp = JSON.stringify([preferences.selected, listStamp(), mesh?.pending_sync, mesh?.error,
            snapshot?.local?.capabilities, snapshot?.peers?.map(r=>[r.result?.node?.capabilities,r.result?.route]), !!operation]);
        if (stamp === pageStamp) return;
        pageStamp = stamp;
        renderProjectList();
        field('project-create').disabled = field('project-empty-create').disabled = !catalog?.devices.some(available);
        field('project-add').disabled = field('project-create').disabled;
        field('project-detail').hidden = field('project-actions').hidden = !p;
        field('project-empty').hidden = !!p || (!!scope && !catalog);
        field('project-empty-create').hidden = !scope;
        field('project-empty-mesh').hidden = !!scope;
        field('project-empty-title').textContent = scope ? '还没有登记项目' : '先接入织域';
        field('project-empty-hint').textContent = scope ? '创建项目并选择第一个工作目录，之后可添加其他设备上的目录。'
            : '加入或创建织域后，就可以在这里登记各台设备的项目目录。';
        field('project-title').textContent = p?.name || '项目空间';
        if (layout.active === PROJECTS) field('footer-context').textContent = context();
        field('project-crumb').textContent = p?.name || '项目列表';
        const summary = p && !p.directories.length ? '目录已全部移除，请添加目录以继续。'
            : scope && !catalog ? '正在读取项目…' : '';
        field('project-summary').textContent = summary;
        field('project-summary').hidden = !summary;
        if (p) {
            const groups = groupedDirectories(p);
            field('project-devices-online').textContent = groups.filter(dirs=>groupOnline(dirs[0])).length + ' / ' + groups.length;
            field('project-directory-count').textContent = field('project-directory-badge').textContent = String(p.directories.length);
            const roster = field('project-roster'), incarnation = mesh.members.find(m=>m.local)?.incarnation;
            const sync = mesh.error ? '同步异常' : mesh.pending_sync?.length ? '待同步' : Array.isArray(mesh.pending_sync) ? '已同步' : '本机名册';
            roster.textContent = sync + (incarnation ? ' · '+incarnation.slice(0,8) : '');
            roster.title = [mesh.error, incarnation && '本机成员代次 '+incarnation].filter(Boolean).join(' · ');
            field('project-directories').replaceChildren(...renderDirectories(p,groups));
        }
        synchronizeLauncher(p);
    }

    function options(select, rows, selected) {
        select.replaceChildren(...rows.map(([value,label,disabled])=>{
            const o=create('option',label); o.value=value; o.disabled=!!disabled; return o;
        }));
        const enabled = rows.filter(r=>!r[2]);
        select.value = enabled.some(r=>r[0]===selected) ? selected : enabled[0]?.[0] || '';
    }

    function deviceOptions(select, selected) {
        options(select,catalog.devices.map(d=>[d.device_id,d.device_name + (d.device_id===catalog.local_device_id?' · 本机':'')
            + (available(d)?'':' · 不可用'),!available(d)]),selected);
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
            const b = button('', () => browse(row.path), 'device-button');
            b.append(consoleIcon('folder'), create('span', row.name, 'device-label'));
            b.title = row.name;
            b.disabled = previewOnly;
            const target = editing?.target;
            if (target && !previewOnly) storageView.hintProjectDirectory(b, {
                source:target.source, connection:target.connection, path:row.path
            });
            folders.append(b);
        }
        if (!folders.children.length && !page.next)
            folders.append(create('p', '没有可浏览的子目录。', 'quiet'));
    }

    async function browse(path, append = false, nativeInput = false) {
        const e = editing;
        if (!e || e.saving) return;
        const ticket = ++e.version, target=e.target;
        e.reading=true;
        if (!append) {
            e.page=null;
            field('picker-path').value=path ?? '';
            field('picker-folders').replaceChildren(create('p','正在读取…','quiet'));
        }
        field('picker-error').textContent='';
        pickerState();
        try {
            checked(target);
            const location={source:target.source,connection:target.connection,path,...(nativeInput?{native_path:true}:{})};
            e.location=location;
            const {preview, response} = storageView.projectDirectory(location, append ? e.page.next : null,
                () => editing===e && e.version===ticket && picker().open);
            // A native-path preview may describe an older canonical parent.
            // Enable its child paths only after the current resolution returns.
            if (!append && preview) renderPickerFolders(preview, false, nativeInput);
            const page = await response;
            if (editing!==e || e.version!==ticket) return;
            checked(target);
            if (target.connection && page.connection!==target.connection) throw Error('存储连接已变更，请重新浏览。');
            renderPickerFolders(page, append);
            e.page=page;
            e.location={source:target.source,connection:target.connection,path:page.path};
            field('picker-path').value=page.native_path || page.path;
            if (!page.native_path) field('picker-error').textContent='请选择可映射到设备实际路径的文件夹。';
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
        field('picker-title').textContent=choose?'选择工作目录':!p?'创建项目':dir?'修改目录':'添加目录';
        field('picker-confirm').textContent=choose?'使用此目录':!p?'创建项目并登记':dir?'保存目录':'确认添加到项目';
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
            const empty=create('option','选择新目录所在设备');
            empty.value=''; empty.disabled=true; select.prepend(empty); select.value='';
        }
        picker().showModal();
        if (!dir || initial) pickDevice(initial?.path);
        else {
            field('picker-path').value='';
            field('picker-folders').replaceChildren();
            field('picker-error').textContent='原登记目录不可用，请选择设备和新的目录。';
            pickerState();
        }
    }

    async function mkdir() {
        const e=editing;
        if (!e || field('picker-mkdir').disabled) return;
        const path = e.page.path, target = e.target;
        const name = await askName('新建文件夹', '文件夹名称');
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

    function mainDirectories(a) {
        return catalog.projects.find(p=>p.id===a.projectId)?.directories
            .filter(d=>d.device_id===a.target?.owner.device_id && available(d)) || [];
    }

    function sessionSettings() {
        const a=launching;
        if (!a) return;
        const session=a.sessions.find(s=>s.id===field('agent-project-session').value);
        const dirs=mainDirectories(a), main=field('agent-project-main');
        options(main,dirs.map(d=>[d.id,d.path]), session?.main_directory || main.value || preferences.agent[a.projectId]?.main);
        if (session) main.value = dirs.some(d=>d.id===session.main_directory && d.path===session.path) ? session.main_directory : '';
        main.disabled=!!session || a.saving || !dirs.length;
        const codex=a.kind==='codex';
        for (const b of field('agent-project-kind').querySelectorAll('button')) b.setAttribute('aria-pressed',String(b.dataset.kind === a.kind));
        field('agent-project-task-label').hidden=!codex;
        field('agent-project-write-label').hidden=!codex;
        field('agent-project-write').disabled=a.saving || !codex;
        field('agent-project-task').required=codex;
        field('agent-project-task').disabled=a.saving;
        field('agent-project-add').hidden=dirs.length>0 || !a.target;
        field('agent-project-add').disabled=a.saving;
        field('agent-project-submit').disabled=!main.value || a.reading || a.saving;
        field('agent-project-submit').textContent = codex ? (session ? '继续 Codex 会话' : '提交 Codex 任务') : '打开 Claude Code 协作台';
        field('agent-project-hint').textContent = '打开工作区可选择模型、思考强度和权限，打开时不会发送消息。';
        field('agent-project-route').textContent = a.target ? deviceRoute(a.target.owner.device_id) : '';
        field('project-agent-state').textContent = a.saving ? '提交中' : a.reading ? '读取会话中' : main.value ? '可执行' : '待选目录';
        field('project-agent-state').dataset.ready = String(!field('agent-project-submit').disabled);
        field('agent-project-session').disabled=a.reading || a.saving || !a.target;
        field('agent-project-chat').disabled=field('agent-project-submit').disabled;
        field('agent-project-kind').disabled=field('agent-project-device').disabled=a.saving;
    }

    async function readSessions(preserveSession = false, force = preserveSession) {
        const a=launching;
        if (!a || a.saving) return;
        if (!preserveSession) field('agent-project-write').value='auto_review';
        const previous = preserveSession ? field('agent-project-session').value : '';
        const ticket=++a.version;
        a.target=bind(device(field('agent-project-device').value));
        a.reading=!!a.target;
        if (!preserveSession) {
            a.sessions=[];
            options(field('agent-project-session'),[['','新建会话']]);
        }
        sessionSettings();
        field('agent-project-error').textContent='';
        if (!a.target) return;
        try {
            const response=await projectHistory(agentTarget(checked(a.target).id),a.projectId,a.kind,force);
            if (a!==launching || ticket!==a.version) return;
            checked(a.target);
            a.sessions=response.sessions;
            const dirs=mainDirectories(a);
            const rows=a.sessions.map(s=>{
                const usable=dirs.some(d=>d.id===s.main_directory && s.path===d.path);
                return [s.id,(s.label || s.id)+' · '+s.path+(usable?'':' · 登记已变化'),!usable];
            });
            if (previous && !rows.some(([id,,disabled])=>id===previous && !disabled)) {
                invalidateLauncher('原会话或主目录已变化，请重新选择执行设备。');
                return;
            }
            options(field('agent-project-session'),[['','新建会话'],...rows],previous);
        } catch (err) {
            if (a===launching && a.version===ticket) field('agent-project-error').textContent=err.message;
        } finally {
            if (a===launching && a.version===ticket) { a.reading=false; sessionSettings(); }
        }
    }

    function invalidateLauncher(message) {
        const a=launching;
        if (!a) return;
        ++a.version;
        // Never redirect a command drafted for a previous path or enrollment.
        launching={projectId:a.projectId,kind:a.kind,sessions:[],version:0,needsSelection:true};
        const devices=field('agent-project-device');
        deviceOptions(devices);
        devices.prepend(new Option('重新选择执行设备',''));
        devices.value='';
        field('agent-project-task').value='';
        options(field('agent-project-session'),[['','新建会话']]);
        field('agent-project-error').textContent=message;
        sessionSettings();
    }

    function synchronizeLauncher(p) {
        const card = field('project-agent-dialog');
        card.hidden = !p?.directories.length;
        if (card.hidden) { launching = null; return; }
        const select = field('agent-project-device');
        if (!launching || launching.projectId !== p.id) {
            const pref = preferences.agent[p.id] || {};
            const initial = p.directories.find(d=>d.device_id===catalog.local_device_id && available(d)) || p.directories.find(available);
            launching = {projectId:p.id,kind:pref.kind==='claude'?'claude':'codex',sessions:[],version:0};
            field('agent-project-task').value='';
            field('agent-project-main').replaceChildren();
            const preferred = available(device(pref.device)) ? pref.device : initial?.device_id;
            deviceOptions(select, preferred || catalog.local_device_id);
            readSessions();
            return;
        }
        const a=launching, current=bind(a.target?.owner), selected=field('agent-project-main').selectedOptions[0];
        if (a.target && (!current || current.connection !== a.target.connection ||
                (selected && !mainDirectories(a).some(d=>d.id===selected.value && d.path===selected.textContent)))) {
            invalidateLauncher('项目目录或设备连接已变化，请重新选择执行设备。');
            return;
        }
        const oldDevice=select.value;
        deviceOptions(select,oldDevice);
        if (a.needsSelection) {
            select.prepend(new Option('重新选择执行设备',''));
            select.value='';
        } else if (!a.target && select.value) {
            readSessions();
            return;
        }
        sessionSettings();
    }

    function requestId(operation, signature, bytes) {
        if (operation.signature !== signature) {
            operation.signature = signature;
            operation.requestId = Array.from(crypto.getRandomValues(new Uint8Array(bytes)), b=>b.toString(16).padStart(2,'0')).join('');
        }
        return operation.requestId;
    }

    async function startAgent(event) {
        event.preventDefault();
        const a=launching;
        if (!a || field('agent-project-submit').disabled) return;
        const domain=scope, name=project()?.name || a.projectId;
        const id=field('agent-project-main').value, session=field('agent-project-session').value;
        const path=field('agent-project-main').selectedOptions[0]?.textContent;
        const codex=a.kind==='codex', task=codex?field('agent-project-task').value:'';
        if (codex && !task.trim()) {
            field('agent-project-error').textContent='请输入本轮指令。'; return;
        }
        // Keep the request ID on an uncertain reply until the submitted operation changes.
        const permissions=codex ? codexPermissions(field('agent-project-write').value) : {};
        const tab=codex?null:window.open('about:blank','_blank');
        if (tab) tab.opener=null;
        a.saving=true; sessionSettings();
        field('agent-project-error').textContent='';
        try {
            const main=mainDirectories(a).find(d=>d.id===id);
            if (!main || main.path!==path) throw Error('主工作目录已变更，请重新选择。');
            const projectRef={project_id:a.projectId,directory_id:id,working_directory:path,
                member:main.member,incarnation:main.incarnation};
            if (!main.member || !main.incarnation) throw Error('主目录缺少成员身份，请刷新项目。');
            const intent={main_directory:id,working_directory:path,session,task,...permissions};
            const receipt=await agentReceipt([domain,a.projectId,a.target.id,main.member,main.incarnation,a.kind],intent);
            if (a!==launching || domain!==currentScope()) throw Error('派单目标已变化，请重新确认。');
            // Bind to the directory and enrollment that the user saw, just
            // like MCP. Never fall back to an older implicitly writable launch.
            const t=checked(a.target);
            const value=await api({action:'node-manage',endpoint:t.id,connection:t.connection,
                operation:codex?'project-codex-submit':'project-claude-open',
                params:codex?{project:projectRef,arguments:{task,...permissions,request_id:receipt.id,
                    skip_git_repo_check:true,...(session?{session:{action:'resume',task_id:session}}:{})}}:
                    {project:projectRef,session,request_id:receipt.id}});
            checked(a.target);
            if (domain!==currentScope()) throw Error('本机织域身份已变化。');
            if (codex && value.record?.id!=='codex_'+receipt.id)
                throw Error('任务回执编号不匹配，请先查询原任务。');
            if (!codex || !value.record.submission_warning) clearAgentReceipt(receipt);
            preferences.agent[a.projectId]={kind:a.kind,device:a.target.owner.device_id,main:id};
            save();
            if (codex) {
                if (a===launching && layout.active === PROJECTS) nodeManagement.open(a.target.id,'tasks',value.record.id);
                show('operation-message','「'+name+'」：'+(value.record.submission_warning || 'Codex 已受理任务 '+value.record.id+'。'));
            } else {
                const opened=await api({action:'claude-open',endpoint:a.target.id,connection:a.target.connection});
                checked(a.target);
                if (domain!==currentScope()) throw Error('本机织域身份已变化。');
                const url=new URL(opened.url);
                url.searchParams.set('project',value.route); url.searchParams.set('session',value.session);
                if (tab && !tab.closed) tab.location.replace(url.href);
                else location.assign(url.href);
            }
            a.saving = false;
            // Switching the inline launcher does not cancel an accepted
            // operation. Preserve the new project's inputs and report the
            // original result without opening its task over the new view.
            if (a===launching) {
                field('agent-project-task').value = '';
                readSessions(false,true);
            }
        } catch(err) {
            if (tab && !tab.closed) tab.close();
            if (a===launching) field('agent-project-error').textContent=err.message;
            else if (domain===currentScope()) show('operation-message','「'+name+'」：'+err.message,'danger');
        } finally { a.saving=false; if (a===launching) sessionSettings(); }
    }

    function init() {
        const on=(id,event,fn)=>field(id).addEventListener(event,fn);
        on('project-refresh','click',()=>reload(true));
        for (const id of ['project-create','project-empty-create']) on(id,'click',()=>openPicker(null));
        on('project-filter','input',renderProjectList);
        on('project-empty-mesh','click',()=>field('mesh-settings').click());
        on('project-name-cancel','click',()=>field('project-name-dialog').close());
        field('project-empty-icon').append(consoleIcon('folder'));
        field('project-agent-icon').append(consoleIcon('bot'));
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
        on('agent-project-kind','click',event=>{
            const kind = event.target.closest('button[data-kind]')?.dataset.kind;
            if (!kind || !launching || launching.saving || kind === launching.kind) return;
            launching.kind=kind;
            readSessions();
        });
        on('agent-project-device','change',()=>{
            if (!launching || launching.saving) return;
            launching.needsSelection=false;
            field('agent-project-main').replaceChildren();
            readSessions();
        });
        on('agent-project-session','change',sessionSettings);
        on('agent-project-form','submit',startAgent);
        on('agent-project-chat','click',()=>{
            const a=launching;
            try {
                const t=checked(a.target);
                const d=mainDirectories(a).find(row=>row.id===field('agent-project-main').value);
                if (!d) throw Error('请重新选择主目录');
                const session=a.sessions.find(s=>s.id===field('agent-project-session').value);
                if (session && (session.main_directory!==d.id || session.path!==d.path)) throw Error('原主目录已变化');
                const group=agentGroup(project(),t.id);
                openProjectChat(t,a.kind,{...group,project:group.directories.find(row=>row.project.directory_id===d.id).project},session);
            } catch(e) { field('agent-project-error').textContent=e.message; }
        });
        on('agent-project-add','click',()=>{
            const a=launching, p=catalog.projects.find(item=>item.id===a?.projectId);
            if (!p || !a.target) return;
            openPicker(p,null,a.target.owner.device_id);
        });
        document.addEventListener('wevia-directory-invalidated',event=>{
            const e=editing, location=e?.location;
            if (!picker().open || !location || !event.detail(location)) return;
            // Revalidate the selected OS directory, not an old Rclone
            // display spelling that may map elsewhere after a config change.
            const retry=e.page?.native_path ?
                {...location,path:e.page.native_path,native_path:true} : location;
            const ticket=++e.version;
            e.page=null; e.location=null; e.reading=false;
            field('picker-folders').replaceChildren();
            field('picker-error').textContent='目录内容已变更，正在重新核验。';
            pickerState();
            // Mutations in this picker already navigate to the newly created
            // folder. Other mutations must refresh the current selection,
            // not let an older response re-enable registration.
            if (!e.saving) queueMicrotask(()=>{
                if (editing===e && e.version===ticket && picker().open)
                    browse(retry.path,false,!!retry.native_path);
            });
        });
        document.addEventListener('wevia-connections-invalidated',event=>{
            const message='目标设备连接已变化，请重新选择。';
            if (editing?.target && event.detail.has(editing.target.id)) { editing=null; closeChanged(picker(),message); }
            if (launching?.target && event.detail.has(launching.target.id)) invalidateLauncher(message);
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
                throw Error('该执行设备的存储暂不可用。');
            if (!picker().open && current()) openPicker(null,null,null,choose,{
                pickerSource:true,id:target.device,name:target.name,source:id,connection:entry.connection,
                platform:entry.platform,start:entry.path});
            return;
        }
        if (!scope) throw Error('请先加入织域。');
        await reload(force);
        if (!current()) return [];
        if (!catalog) throw Error(field('project-error').textContent || '项目列表暂不可用。');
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
            !sameMember(owner,root.target.owner) || !available(owner))throw Error('项目目录已变化，请刷新列表。');
        return checked(root.target);
    }

    return {context, agentDirectories, checkedRoot, show() {
        if (!initialized) init();
        resetDomain();
        renderPage();
        reload();
    }};
})();

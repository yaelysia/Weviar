'use strict';

const projectView = (() => {
    const field = id => document.getElementById(id);
    const picker = () => field('project-picker');
    const agentDialog = () => field('project-agent-dialog');
    let scope, preferences, catalog, pending, nextRead = 0, readVersion = 0;
    let editing, launching, initialized = false, catalogStamp = '';
    const project = () => catalog?.projects.find(p => p.id === preferences?.selected);
    const device = id => catalog?.devices.find(d => d.device_id === id);
    const source = id => snapshot.storage_devices?.find(s => s.id === (id === catalog.local_device_id ? 'local' : 'peer/' + id));
    const sameMember = (a,b) => !!a && !!b && a.member === b.member && a.incarnation === b.incarnation;
    const currentScope = () => snapshot?.mesh?.domain && snapshot.mesh.domain + '/' + (snapshot.directory_self || snapshot.local.endpoint);
    const prefsKey = () => 'wevia.projects.' + scope;

    function save() {
        try { localStorage.setItem(prefsKey(), JSON.stringify(preferences)); } catch {}
    }

    function select(id) {
        preferences.selected = id;
        save();
        renderPage();
    }

    // Each action captures both the mesh enrollment and the paired connection it showed.
    function bind(owner) {
        const entry = source(owner?.device_id);
        const actual = snapshot.mesh?.members?.find(m => m.endpoint === owner?.device_id);
        if (!entry || !actual || !sameMember(actual, owner) || !sameMember(device(owner.device_id), owner) ||
                owner.active === false || !owner.available || (entry.kind === 'peer' && !entry.connection)) return null;
        return {owner, id:entry.id === 'local' ? LOCAL : owner.device_id, source:entry.id,
            connection:entry.connection, platform:entry.platform, start:entry.path};
    }

    function checked(target) {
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
        catalogStamp = ''; nextRead = 0;
        if (picker().open) picker().close();
        if (agentDialog().open) agentDialog().close();
        editing = launching = null;
        try { preferences = JSON.parse(localStorage.getItem(prefsKey())); } catch { preferences = null; }
        if (!preferences || typeof preferences !== 'object') preferences = {};
        if (!preferences.agent || typeof preferences.agent !== 'object') preferences.agent = {};
        show('project-error', '');
        renderPage();
    }

    async function reload(force = false) {
        if (!scope || (!force && (pending || Date.now() < nextRead))) return;
        const ticket = ++readVersion;
        nextRead = Date.now() + 6000;
        pending = ticket;
        try {
            const value = await api({action:'project-list'});
            if (ticket !== readVersion || currentScope() !== scope) return;
            catalog = value;
            if (!project()) preferences.selected = value.projects[0]?.id || '';
            show('project-error', '');
            renderPage();
        } catch (e) {
            if (ticket === readVersion) {
                show('project-error', e.message);
                if (!catalog) field('project-summary').textContent = '项目列表暂不可用。';
            }
        } finally { if (ticket === readVersion) pending = null; }
    }

    function openDirectory(dir, terminal) {
        try {
            const target = checked(bind(dir));
            if (!terminal) return openDeviceStorage(target.id, dir.path, target.connection);
            const peer = target.id === LOCAL ? {endpoint:LOCAL, name:snapshot.local.name} : findPeer(target.id);
            if (!peer) throw Error('终端连接不可用。');
            openTab('sessions', peer);
            changeTerminalSession({kind:'sessions',endpoint:target.id}, 'new', undefined, dir.path);
        } catch (e) { show('project-error', e.message); }
    }

    async function mutate(payload) {
        const domain = scope;
        const value = await api(payload);
        if (domain === currentScope()) {
            if (payload.action === 'project-create') preferences.selected = value.project_id;
            save();
            await reload(true);
        }
    }

    function editName(p) {
        const name = window.prompt('项目名称', p.name)?.trim();
        if (name && name !== p.name)
            mutate({action:'project-rename',project_id:p.id,name}).catch(e => show('project-error', e.message));
    }

    function removeRecord(p, dir) {
        const label = dir ? '移除目录登记「' + dir.path + '」？' : '删除项目「' + p.name + '」及其目录登记？';
        if (window.confirm(label + ' 设备上的文件将保留。'))
            mutate({action:dir?'project-directory-remove':'project-remove',project_id:p.id,directory_id:dir?.id})
                .catch(e => show('project-error', e.message));
    }

    function renderDirectories(p) {
        const groups = new Map();
        for (const d of p.directories) {
            // Two enrollments can occupy the same endpoint at different times.
            const key = [d.device_id,d.member,d.incarnation].join('/');
            if (!groups.has(key)) groups.set(key, []);
            groups.get(key).push(d);
        }
        return Array.from(groups.values(), dirs => {
            const first = dirs[0], active = sameMember(device(first.device_id),first) && first.active !== false;
            const online = active && available(device(first.device_id));
            const label = active ? (online ? '在线' : '设备不可用') : '原成员已离开';
            const heading = el('h4','',txt(first.device_name || first.device_id),statusText(label, online?'good':'none'));
            heading.title = first.device_id;
            const rows = dirs.map(d => {
                const open = button('打开文件夹', () => openDirectory(d, false));
                const terminal = button('打开终端', () => openDirectory(d, true));
                open.disabled = terminal.disabled = !available(d);
                const peer = d.device_id === catalog.local_device_id ? snapshot.local : findPeer(d.device_id)?.result?.node;
                terminal.disabled ||= !peer?.capabilities?.includes('terminal.sessions') || !!operation;
                const path = el('div','grow',el('span','mono',d.path));
                if (online && !d.available) path.append(create('p','路径不可用','quiet'));
                return el('div','setting-row',path,el('div','actions',open,terminal,
                    button('修改',()=>openPicker(p,d)),button('移除',()=>removeRecord(p,d),'danger')));
            });
            return el('section','project-group',heading,el('div','panel',...rows));
        });
    }

    function renderPage() {
        const p = project(), projects = catalog?.projects || [];
        const stamp = JSON.stringify([scope,catalog,preferences.selected,snapshot?.mesh?.members,
            snapshot?.storage_devices,snapshot?.peers?.map(r=>r.result?.node?.capabilities),!!operation]);
        if (stamp === catalogStamp) return;
        catalogStamp = stamp;
        field('project-list').replaceChildren(...projects.map(row=>{
            const b = button('',()=>select(row.id),'device-button');
            b.append(consoleIcon('folder'),create('span',row.name,'device-label'));
            b.setAttribute('aria-pressed',String(row.id===p?.id)); b.title=row.name;
            return b;
        }));
        field('project-create').disabled = !catalog?.devices.some(available);
        field('project-detail').hidden = field('project-actions').hidden = !p;
        field('project-title').textContent = p?.name || '项目空间';
        field('project-crumb').textContent = p?.name || '项目列表';
        field('project-summary').textContent = p
            ? p.directories.length+' 个目录 · '+new Set(p.directories.map(d=>d.device_id)).size+' 台设备'
            : !scope ? '先加入或创建织域，即可登记项目目录。'
            : !catalog ? '正在读取项目…' : '从左侧创建项目，选择第一个文件夹。';
        field('project-directories').replaceChildren(...(p ? renderDirectories(p) : []));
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

    // Windows SFTP listings express drive roots as /C:/; Agent and terminal arguments need a native absolute path.
    function nativePath(target, path) {
        if (target.platform !== 'windows' || target.id === LOCAL) return path;
        if (/^\/?[a-z]:\//i.test(path)) return path.replace(/^\//,'').replaceAll('/','\\');
        return path.startsWith('//') && path.slice(2).split('/').filter(Boolean).length >= 2 ? path.replaceAll('/','\\') : '';
    }

    function pickerState() {
        const e = editing;
        const ready = e && !e.reading && !e.saving && !!e.page && e.page.path === field('picker-path').value;
        field('picker-confirm').disabled = !ready || !nativePath(e.target,e.page.path) ||
            (!e.p && !field('picker-name').value.trim());
        field('picker-up').disabled = !ready || e.page.parent === e.page.path;
        field('picker-mkdir').disabled = !ready || !nativePath(e.target,e.page.path);
        field('picker-more').hidden = !ready || !e.page.next;
        field('picker-device').disabled = field('picker-close').disabled = !!e?.saving;
        field('picker-jump').inert = field('picker-folders').inert = !!e?.saving;
    }

    async function browse(path, append = false) {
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
            const page=await api({action:'storage-browse',location:{source:target.source,connection:target.connection,path},
                after:append?e.page.next:null});
            if (editing!==e || e.version!==ticket) return;
            checked(target);
            if (target.connection && page.connection!==target.connection) throw Error('存储连接已变更，请重新浏览。');
            const dirs=page.entries.filter(row=>row.directory && !row.path_error);
            if (!append) field('picker-folders').replaceChildren();
            for (const row of dirs) {
                const b=button('',()=>browse(row.path),'device-button');
                b.append(consoleIcon('folder'),create('span',row.name,'device-label'));
                b.title=row.name;
                field('picker-folders').append(b);
            }
            if (!field('picker-folders').children.length)
                field('picker-folders').append(create('p','没有可浏览的子目录。','quiet'));
            e.page=page;
            field('picker-path').value=page.path;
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
        browse(path ?? e.target?.start ?? '');
    }

    function openPicker(p, dir, preferredDevice, afterSave) {
        const initial = dir && available(dir) ? dir : null;
        editing={p,dir,afterSave,version:0};
        field('picker-title').textContent=!p?'创建项目':dir?'修改目录':'添加目录';
        field('picker-confirm').textContent=!p?'创建项目并登记':dir?'保存目录':'确认添加到项目';
        field('picker-name-label').hidden=!!p;
        field('picker-name').value='';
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
        const name=window.prompt('新文件夹名称');
        if (!name) return;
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
            await mutate({action:!e.p?'project-create':e.dir?'project-directory-update':'project-directory-add',
                project_id:e.p?.id,directory_id:e.dir?.id,device_id:owner.device_id,member:owner.member,
                incarnation:owner.incarnation,path:nativePath(t,e.page.path),name:e.p?undefined:field('picker-name').value.trim()});
            if (e!==editing) return;
            editing=null;
            picker().close();
            e.afterSave?.();
        } catch (err) { if (editing===e) field('picker-error').textContent=err.message; }
        finally { if (editing===e) { e.saving=false; pickerState(); } }
    }

    function agentParams(a, operation, params) {
        const t=checked(a.target);
        return api({action:'node-manage',endpoint:t.id,connection:t.connection,operation,
            params:{project_id:a.projectId,agent:a.kind,...params}});
    }

    function mainDirectories(a) {
        return catalog.projects.find(p=>p.id===a.projectId)?.directories
            .filter(d=>d.device_id===a.target?.owner.device_id && available(d)) || [];
    }

    function sessionSettings() {
        const a=launching;
        if (!a) return;
        const session=a.sessions.find(s=>s.id===field('agent-project-session').value);
        const dirs=mainDirectories(a);
        const main=field('agent-project-main');
        options(main,dirs.map(d=>[d.id,d.path]),session?.main_directory || main.value || preferences.agent[a.projectId]?.main);
        if (session) main.value = dirs.some(d=>d.id===session.main_directory && d.path===session.path) ? session.main_directory : '';
        main.disabled=!!session || a.saving;
        const codex=a.kind==='codex';
        field('agent-project-task-label').hidden=!codex;
        field('agent-project-task').required=codex;
        field('agent-project-add').hidden=dirs.length>0 || !a.target;
        field('agent-project-submit').disabled=!main.value || a.reading || a.saving;
        field('agent-project-submit').textContent=session?'恢复会话':(codex?'提交任务':'打开 Claude Code');
        field('agent-project-session').disabled=a.reading || a.saving;
        field('agent-project-kind').disabled=field('agent-project-device').disabled=field('agent-project-close').disabled=a.saving;
    }

    async function readSessions() {
        const a=launching;
        const ticket=++a.version;
        a.kind=field('agent-project-kind').value;
        a.target=bind(device(field('agent-project-device').value));
        a.sessions=[]; a.reading=true;
        options(field('agent-project-session'),[['','新建会话']]);
        sessionSettings();
        field('agent-project-error').textContent='';
        try {
            const response=await agentParams(a,'project-agent-sessions',{});
            if (a!==launching || ticket!==a.version) return;
            checked(a.target);
            a.sessions=response.sessions;
            const dirs=mainDirectories(a);
            const rows=a.sessions.map(s=>{
                const usable=dirs.some(d=>d.id===s.main_directory && s.path===d.path);
                return [s.id,(s.label || s.id)+' · '+s.path+(usable?'':' · 登记已变化'),!usable];
            });
            options(field('agent-project-session'),[['','新建会话'],...rows]);
        } catch (err) {
            if (a===launching && a.version===ticket) field('agent-project-error').textContent=err.message;
        } finally {
            if (a===launching && a.version===ticket) { a.reading=false; sessionSettings(); }
        }
    }

    function openAgent(p, preferredDevice, draft) {
        const pref=preferences.agent[p.id] || {};
        launching={projectId:p.id,sessions:[],version:0,saving:false};
        field('agent-project-kind').value=draft?.kind || pref.kind || 'codex';
        field('agent-project-task').value=draft?.task || '';
        field('agent-project-main').replaceChildren();
        const local=p.directories.find(d=>d.device_id===catalog.local_device_id && available(d));
        const initial=local || p.directories.find(available);
        deviceOptions(field('agent-project-device'),preferredDevice || pref.device || initial?.device_id || catalog.local_device_id);
        agentDialog().showModal();
        readSessions();
    }

    async function startAgent(event) {
        event.preventDefault();
        const a=launching;
        if (!a || field('agent-project-submit').disabled) return;
        const id=field('agent-project-main').value, session=field('agent-project-session').value;
        const task=field('agent-project-task').value;
        const codex=a.kind==='codex';
        if (codex && !task.trim()) {
            field('agent-project-error').textContent='请输入本轮指令。'; return;
        }
        // Keep the request ID on an uncertain reply until the submitted operation changes.
        const signature=JSON.stringify([a.target.id,a.target.connection,a.kind,id,session,task]);
        if (a.signature!==signature) {
            a.signature=signature;
            a.requestId=Array.from(crypto.getRandomValues(new Uint8Array(12)),b=>b.toString(16).padStart(2,'0')).join('');
        }
        const tab=codex?null:window.open('about:blank','_blank');
        if (tab) tab.opener=null;
        a.saving=true; sessionSettings();
        field('agent-project-error').textContent='';
        try {
            const main=mainDirectories(a).find(d=>d.id===id);
            if (!main) throw Error('主工作目录已变更，请重新选择。');
            const value=await agentParams(a,'project-agent-open',{main_directory:id,session,task:codex?task:'',
                request_id:a.requestId});
            checked(a.target);
            if (a!==launching) throw Error('执行设备已变更。');
            preferences.agent[a.projectId]={kind:a.kind,device:a.target.owner.device_id,main:id};
            save();
            if (codex) {
                agentDialog().close();
                nodeManagement.open(a.target.id,'agents',value.record.id);
                show('operation-message',value.record.submission_warning || 'Codex 已受理任务 '+value.record.id+'。');
            } else {
                const opened=await api({action:'claude-open',endpoint:a.target.id,connection:a.target.connection});
                checked(a.target);
                if (a!==launching) throw Error('执行设备已变更。');
                const url=new URL(opened.url);
                url.searchParams.set('project',value.route); url.searchParams.set('session',value.session);
                agentDialog().close();
                if (tab && !tab.closed) tab.location.replace(url.href);
                else location.assign(url.href);
            }
        } catch(err) {
            if (tab && !tab.closed) tab.close();
            if (a===launching) field('agent-project-error').textContent=err.message;
        } finally { if (a===launching) { a.saving=false; sessionSettings(); } }
    }

    function init() {
        const on=(id,event,fn)=>field(id).addEventListener(event,fn);
        on('project-refresh','click',()=>reload(true));
        on('project-create','click',()=>openPicker(null));
        on('project-add','click',()=>openPicker(project()));
        on('project-rename','click',()=>editName(project()));
        on('project-remove','click',()=>removeRecord(project()));
        on('project-agent','click',()=>openAgent(project()));
        on('picker-device','change',()=>pickDevice());
        on('picker-name','input',pickerState);
        on('picker-path','input',pickerState);
        on('picker-jump','submit',e=>{e.preventDefault();browse(field('picker-path').value);});
        on('picker-more','click',()=>browse(editing.page.path,true));
        on('picker-up','click',()=>browse(editing.page.parent));
        on('picker-mkdir','click',mkdir);
        on('picker-confirm','click',register);
        on('picker-close','click',()=>picker().close());
        on('project-picker','cancel',event=>{if(editing?.saving) event.preventDefault();});
        on('project-picker','close',()=>{if(!picker().open) editing=null;});
        on('agent-project-close','click',()=>agentDialog().close());
        on('project-agent-dialog','cancel',event=>{if(launching?.saving) event.preventDefault();});
        on('project-agent-dialog','close',()=>{if(!agentDialog().open) launching=null;});
        on('agent-project-kind','change',readSessions);
        on('agent-project-device','change',readSessions);
        on('agent-project-session','change',sessionSettings);
        on('agent-project-form','submit',startAgent);
        on('agent-project-add','click',()=>{
            const owner=launching.target.owner.device_id, p=project();
            const draft={kind:launching.kind,task:field('agent-project-task').value};
            agentDialog().close();
            openPicker(p,null,owner,()=>{const saved=project(); if(saved?.id===p.id) openAgent(saved,owner,draft);});
        });
        document.addEventListener('wevia-connections-invalidated',event=>{
            if (editing?.target && event.detail.has(editing.target.id)) picker().close();
            if (launching?.target && event.detail.has(launching.target.id)) agentDialog().close();
        });
        initialized=true;
    }

    return {show() {
        if (!initialized) init();
        resetDomain();
        renderPage();
        reload();
    }};
})();

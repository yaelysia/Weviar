'use strict';

// 只负责显示和本机的选择。成员身份、收据、原始编号、文件位置和附件投递都由织域管理。
function createMessages(request, reveal) {
    const ui = name => document.getElementById('messages-' + name);
    const {make, icon} = WeviarUI;
    const id = () => crypto.randomUUID().replaceAll('-', '');
    const key = ref => JSON.stringify([ref.endpoint, ref.member, ref.incarnation]);
    const peerOf = m => data.peers.find(p => key(p.member) === key(m.peer));
    const route = peer => ({device:peer.id, connection:peer.connection, owner:data.owner});
    const notice = (text, error = false) => { ui('notice').textContent = text; ui('notice').hidden = !text; ui('notice').classList.toggle('near', error); };
    let data = {peers:[],messages:[]}, active = '', visible = false, timer, checking = false;
    let revision = '', listing = false, again = false, browseToken = 0;
    let requested = '', refreshedAt=0;
    const refreshInterval=4500;
    const drafts = new Map(), checks = new Map(), sending = new Set();
    let pickerTarget = null;
    const target = () => data.enabled && data.peers.find(p => key(p.member) === active);
    function closePicker() {
        pickerTarget = null;
        browseToken++;
        if (ui('picker').open) ui('picker').close();
    }
    function validPicker() {
        const to = target();
        return visible && !document.hidden && pickerTarget && pickerTarget.peer === active &&
            to && to.connection === pickerTarget.connection && !sending.has(active);
    }
    function sendBody(to,message,request_id) {
        return {action:'messages-send',...route(to),request_id,text:message.text,
            files:message.files.map(f => ({source:'local',path:f.path}))};
    }
    function syncSend() {
        const message = draft();
        const bytes = new TextEncoder().encode(message.text).length;
        const max = message.files.length || /^https?:\/\/\S+$/.test(message.text) ? 8192 : 49152;
        const busy = sending.has(active);
        const to = target();
        const oversized = to && new TextEncoder().encode(JSON.stringify(sendBody(to,message,'0'.repeat(32)))).length > 65536;
        ui('send').disabled = !to || busy || bytes > max || oversized || (!message.text.trim() && !message.files.length);
        const how = busy ? '正在发送…' : '发送';
        ui('send').lastElementChild.textContent = ui('send').title = how;
        ui('size').textContent = bytes > max ? '内容超过 ' + (max / 1024) + ' KiB，请缩短，或改成发文件' :
            oversized ? '编码后整条消息超过 64 KiB，请缩短正文或减少附件。' : '';
        ui('size').hidden = !ui('size').textContent;
    }
    const draft = () => {
        if (!drafts.has(active)) drafts.set(active, {text:'',files:[]});
        return drafts.get(active);
    };
    const failedReads = new Set(), fileInfo = new Map();
    const feed = ui('items');
    const scroller = ui('feed');
    let shown = [], reading = false, wanted = [], history = null;
    const viewing = () => visible && !document.hidden && !ui('picker').open && !ui('view').hidden;
    function inView(element) {
        const box = element.getBoundingClientRect(), area = scroller.getBoundingClientRect();
        return element.isConnected && box.width > 0 && Math.min(box.bottom,area.bottom,innerHeight) >
            Math.max(box.top,area.top,0);
    }
    // 消息真正出现在眼前才标为已读。每一轮都重新检查，写入途中用户可能已经切走。
    async function readVisible() {
        if (reading || !viewing()) return;
        reading = true;
        let dirty = false;
        try {
            while (viewing()) {
                const next = shown.find(({m,bubble}) => !m.read && !failedReads.has(m.id) &&
                    key(m.peer) === active && inView(bubble));
                if (!next) break;
                const {m} = next, owner = data.owner;
                try {
                    const result = await request({action:'messages-read',owner,item_id:m.id,request_id:id()});
                    if (result.read !== true) throw Error('暂未确认已读');
                    if (key(data.owner) === key(owner)) {
                        const stats = data.threads?.find(t => key(t.peer) === key(m.peer));
                        if (stats && !m.read && stats.unread > 0) stats.unread--;
                        m.read = true;
                        const current = data.messages.find(x=>x.incoming && x.id === m.id && key(x.peer) === key(m.peer));
                        if (current) current.read = true;
                        dirty = true;
                    }
                } catch {
                    if (key(data.owner) === key(owner)) { failedReads.add(m.id); dirty = true; }
                }
            }
        } finally {
            reading = false;
            if (dirty && visible) paint();
        }
    }
    scroller.addEventListener('scroll',readVisible,{passive:true});
    new ResizeObserver(readVisible).observe(scroller);
    const fileKey = (m,i) => JSON.stringify([key(data.owner),key(m.peer),m.id,i,peerOf(m)?.connection]);
    const fileLabel = (m,i) => m.files?.[i]?.name || fileInfo.get(fileKey(m,i))?.name ||
        '没有读到名称的文件' + (m.item.files.length > 1 ? ' ' + (i+1) : '');
    function summary(m) {
        if (m.item.kind !== 'files') return m.item.text || m.item.url;
        const n = m.item.files.length;
        const name = m.files?.[0]?.name || fileInfo.get(fileKey(m,0))?.name;
        return name ? name + (n > 1 ? ' 等 ' + n + ' 个文件' : '') : n + ' 个文件，' + state(m);
    }
    // 早期没有收成的附件只留下引用，没有名称。只在用户要求时查名称，不换算成路径，也不重发。
    async function lookup(m,i,ref,peer,control) {
        const token = fileKey(m,i);
        control.disabled = true;
        control.textContent = '正在查询…';
        try {
            const info = await request({action:'storage-file-info',location:{
                source:'peer/'+peer.id,connection:peer.connection,object:ref}});
            if (token !== fileKey(m,i) || !visible || key(m.peer) !== active) return;
            if (!info.name || info.directory || info.version !== ref.version)
                throw Error('这个文件已经变化，请让对方重新发送。');
            fileInfo.set(token,{name:info.name,size:info.size});
            paint();
        } catch (e) {
            if (control.isConnected && visible && active === key(m.peer)) notice(e.message || '暂时查不到文件名。', true);
        } finally {
            control.disabled = false;
            control.textContent = '查询文件名';
        }
    }
    function drawFiles(bubble,m) {
        m.item.files.forEach((ref,i) => {
            const file = m.files?.[i] || {}, name = create('span', fileLabel(m,i), 'grow msg-name'), size = file.size ?? fileInfo.get(fileKey(m,i))?.size;
            name.dir = 'auto';
            const row = make('div','msg-file', icon('file'), name, Number.isFinite(size) && size >= 0 ? create('span', WeviarUI.size(size), 'meta') : null);
            if (file.folder) row.append(btn('打开所在目录', () => reveal(file.folder)), btn('复制路径', () => copy(file.folder), 'plain'));
            else if (m.incoming) {
                const peer = peerOf(m);
                if (file.error) row.append(create('span',file.error,'meta near'));
                else if (m.item.files.length > 1) row.append(create('span', ({running:'正在接收',pending:'等待接收',complete:'已保存',cancelled:'已停止'})[file.phase] || '没有收到', 'meta'));
                if (!file.name && !fileInfo.has(fileKey(m,i)) && peer?.phone && ref.owner && key(ref.owner) === key(peer.member) && ref.version) {
                    const info = btn('查询文件名', () => lookup(m,i,ref,peer,info));
                    row.append(info);
                }
            }
            bubble.append(row);
        });
    }
    function state(m) {
        if (m.delivery !== 'received') return '不确定有没有送到';
        if (m.item.kind !== 'files') return m.incoming ? (m.read ? '' : '未读') : (m.read ? '对方已读' : '已送达');
        if (m.attachment === 'interrupted') {
            const saved = m.files?.filter(file=>file.folder).length || 0;
            return saved ? '接收中断，已保存 ' + saved + ' 个，共 ' + m.item.files.length + ' 个' : m.incoming ? '接收中断，没有保存' : '对方接收中断';
        }
        return {pending:'等待接收',receiving:'正在接收附件',
            complete:m.incoming?'已保存':m.read?'对方已保存并已读':'对方已保存'}[m.attachment] || '只确认送到了消息';
    }
    function fileChips() {
        ui('files').hidden = !draft().files.length;
        ui('files').replaceChildren(...draft().files.map((file, index) => {
            const drop = button('', () => {
                if (sending.has(active)) return;
                draft().files.splice(index, 1);
                fileChips();
            });
            drop.append(icon('x'));
            drop.setAttribute('aria-label', '移除 ' + file.name);
            return make('span', 'tag', create('span', file.name, 'cut'), drop);
        }));
        syncSend();
    }
    // 现在的成员用设备 ID 作地址。同一台设备以前的身份另外带上当时的代次。
    const addressOf = (k, group) => { const ref = JSON.parse(k); return group?.peer ? [ref[0]] : [ref[0], ref[2]]; };
    function choose(k) {
        // 窄屏点开已经选中的设备时内容没有变，但这时才真正看到消息。
        wanted = [];
        if (active === k && !history && !requested) return void readVisible();
        history = null;
        closePicker();
        requested = '';
        active = k;
        notice(draft().notice || '');
        ui('input').value = draft().text;
        paint(true);
    }
    async function earlier(first, remaining) {
        const selected = active, owner = data.owner, previous = history;
        try {
            const query = {action:'messages-list',owner,peer:first.peer,before:{time:first.time,id:first.id}};
            const result = await request(query);
            if (active!==selected || previous!==history || key(owner)!==key(data.owner) || key(owner)!==key(result.owner)) return;
            if (!result.messages.length) return notice('没有更早的消息了。');
            history = {selected,query,rows:result.messages,remaining:remaining-result.messages.length};
            paint(true);
        } catch (e) { notice(e.message,true); }
    }
    function paint(scroll = false) {
        const groups = new Map(data.peers.map(p => [key(p.member), {name:p.name, peer:p, rows:[]}]));
        for (const row of data.messages) {
            const k = key(row.peer);
            if (!groups.has(k)) groups.set(k, {name:'以前的设备 ' + row.peer.endpoint.slice(0,8), rows:[]});
            groups.get(k).rows.push(row);
        }
        const sorted = [...groups.entries()].sort((a,b) => (b[1].rows.at(-1)?.time || 0) - (a[1].rows.at(-1)?.time || 0));
        const previous = active;
        // 从设备页打开时，如果原来的成员刚好退出，不能改选（并自动标为已读）别的会话。
        if (requested) active = requested;
        else if (!active) active = sorted[0]?.[0] || '';

        ui('warning').hidden = !data.skipped;
        ui('warning').textContent = data.skipped ? '有 ' + data.skipped + ' 条消息读不出来，原来的文件都还在。' : '';
        if (wanted.length) {
            // 地址里的设备可能还没读到，读到以前先不选。
            const match = sorted.find(([k, group]) => addressOf(k, group).join('/') === wanted.join('/'));
            active = match?.[0] || '';
            if (match) wanted = [];
        }
        if (pickerTarget && !validPicker()) closePicker();
        const threads = new Map((data.threads||[]).map(t=>[key(t.peer),t]));
        ui('nav').replaceChildren(...(sorted.length ? sorted.map(([k, group]) => {
            const last = group.rows.at(-1), unread = threads.get(k)?.unread ?? group.rows.filter(m => m.incoming && !m.read).length;
            const item = link('#/messages/' + addressOf(k, group).map(encodeURIComponent).join('/'), 'item', WeviarUI.thread(JSON.parse(k)[0]),
                make('span', 'cut', create('b', group.name), create('br'), create('span', last ? summary(last) : '还没有消息', 'meta')), unread ? create('span', String(unread), 'count') : create('span', last ? WeviarUI.when(last.time) : '', 'meta'));
            setCurrent(item, k === active);
            item.addEventListener('click', event => {
                if (event.ctrlKey || event.metaKey || event.shiftKey) return;
                event.preventDefault();
                ui('view').setAttribute('data-detail', '');
                choose(k);
                trail(MESSAGES, addressOf(k, group));
            });
            return item;
        }) : [create('p', '还没有可以互传消息的设备。', 'sub msg-none')]));
        const current = groups.get(active);
        const enabled = !!current?.peer && data.enabled;
        ui('title').replaceChildren(current ? WeviarUI.dev(JSON.parse(active)[0], current.name) : '消息');
        ui('subtitle').textContent = !data.enabled ? '本机没有启用手机接入，在「设置」的「织域成员」里启用后才能收发消息。' :
            !current ? (active || requested || wanted.length ? '找不到指定身份的会话，请重新选择设备。' : '') : !enabled ? '这台设备已经不在织域里，只能查看以前的消息。' : '';
        ui('subtitle').hidden = !ui('subtitle').textContent;
        if (visible && current && !requested) trail(MESSAGES, addressOf(active, current), true);
        ui('input').placeholder = current ? '发给 ' + current.name : '';
        ui('compose').hidden = !enabled;
        ui('input').disabled = ui('attach').disabled = ui('send').disabled = sending.has(active);
        if (previous !== active) {
            notice(draft().notice || '');
            ui('input').value = draft().text;
        }
        fileChips();
        shown = [];
        const bottom = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 60;
        const top = scroller.scrollTop;
        feed.replaceChildren();
        const past = current && history?.selected === active ? history : null;
        const rows = past?.rows || current?.rows || [];
        const remaining = past?.remaining ?? ((threads.get(active)?.total||0)-rows.length);
        if (past) feed.append(button('返回最新消息',()=>{history=null;paint(true);},'link'));
        if (rows.length && remaining>0) feed.append(button('查看更早的消息',()=>earlier(rows[0],remaining),'link'));
        if (!rows.length && !requested && !wanted.length) feed.append(make('div', 'empty', create('b', current ? '还没有消息' : '还没有可以互传消息的设备'),
            create('p', current ? '可以发文字、链接和本机的文件。对方收到后会显示在这里。' : '手机安装织域并加入后，就能在这里互传文字和文件。')));
        for (const m of rows) {
            const bubble = make('div', 'said', m.incoming ? create('p', current.name, 'who') : null), texts = [m.item.text && create('p', m.item.text, 'said-text')];
            if (!m.incoming) bubble.dataset.me = '';
            if (m.item.url) {
                const address = create('a', m.item.url, 'link msg-name');
                if (/^https?:\/\/[^\s]+$/i.test(m.item.url)) {
                    address.href = m.item.url;
                    address.target = '_blank';
                    address.rel = 'noopener noreferrer';
                }
                texts.push(address);
            }
            bubble.append(...texts.filter(Boolean));
            if (m.item.kind === 'files') drawFiles(bubble,m);
            const time = create('span', WeviarUI.when(m.time) + (state(m) ? '，' + state(m) : '')), meta = make('div', 'meta msg-meta', time);
            time.title = WeviarUI.stamp(m.time);
            meta.toggleAttribute('data-me', !m.incoming);
            if (m.item.text || m.item.url) meta.append(button('复制', () => copy(m.item.text || m.item.url), 'link'));
            if (m.incoming && !m.read) {
                shown.push({m,bubble});
                if (failedReads.has(m.id)) meta.append(button('重新标为已读', () => {
                    failedReads.delete(m.id);
                    readVisible();
                }, 'link'));
            }
            if (!m.incoming && current.peer && (!m.read || (m.item.kind === 'files' && m.attachment !== 'complete')))
                meta.append(button(m.delivery === 'received' ? '刷新状态' : '核对结果', () => receipt(m,true), 'link'));
            feed.append(bubble,meta);
        }
        scroller.scrollTop = scroll || previous !== active || bottom ? scroller.scrollHeight : top;
        void readVisible();
    }
    async function copy(text) {
        try { await navigator.clipboard.writeText(text); notice('已复制'); }
        catch { notice('浏览器不允许写入剪贴板，请选中后手动复制。', true); }
    }
    async function receipt(m, manual) {
        if (checking || !peerOf(m)) return;
        checking = true;
        try {
            await request({action:'messages-receipt',...route(peerOf(m)),request_id:m.id});
            if (manual) notice('已更新');
            await refresh(true);
        } catch (e) { if (manual) notice(e.message, true); }
        finally { checking = false; }
    }
    function due() {
        if (checking || !visible || document.hidden) return;
        const now = Date.now();
        const candidates = data.messages.filter(m => !m.incoming && peerOf(m) &&
            (['pending','receiving'].includes(m.attachment) ||
                (now >= m.time && now - m.time < 120000 && (m.delivery === 'unknown' || !m.read))));
        const ids = new Set(candidates.map(m => m.id));
        for (const id of checks.keys()) if (!ids.has(id)) checks.delete(id);
        for (const m of candidates.reverse()) {
            const phase = ['pending','receiving'].includes(m.attachment) ? 'files' : m.delivery;
            const entry = checks.get(m.id)?.phase === phase ? checks.get(m.id) : {count:0,next:0};
            const max = phase === 'files' ? 9 : phase === 'unknown' ? 3 : 5;
            if (entry.count >= max || entry.next > now) continue;
            checks.set(m.id,{phase,count:entry.count+1,next:now+Math.min(60000,4000*2**entry.count)});
            void receipt(m,false);
            break;
        }
    }
    function schedule() {
        clearTimeout(timer);
        if (!visible || document.hidden) return;
        timer = setTimeout(async () => {
            await refresh();
            if (visible && !document.hidden) due();
        }, refreshedAt ? Math.max(0,refreshedAt+refreshInterval-Date.now()) : refreshInterval);
    }
    let historyRequested=false;
    async function refresh(reloadHistory=false) {
        refreshedAt=0;
        if (!visible || document.hidden) return;
        historyRequested ||= reloadHistory;
        if (listing) { again = true; return; }
        listing = true;
        try {
            const past=history;
            const reload=past && (historyRequested || past.rows.some(m=>m.incoming && ['pending','receiving'].includes(m.attachment)));
            historyRequested=false;
            const next = await request({action:'messages-list',if_revision:revision && data.revision || undefined});
            if (!visible) return;
            refreshedAt=Date.now();
            const signature = next.unchanged ? revision : next.revision || JSON.stringify(next);
            if (!next.unchanged && signature !== revision) {
                if (data.owner && (!next.owner || key(data.owner) !== key(next.owner))) {
                    closePicker();
                    drafts.clear();
                    checks.clear();
                    failedReads.clear();
                    fileInfo.clear();
                    sending.clear();
                    active = '';
                    history = null;
                    ui('input').value = '';
                }
                for (const row of next.messages) {
                    if (row.incoming) continue;
                    const peer = key(row.peer);
                    const saved = drafts.get(peer);
                    if (saved?.attempt?.id === row.id && !sending.has(peer) &&
                        saved.attempt.signature === JSON.stringify([saved.text,saved.files.map(f => f.path)])) {
                        drafts.delete(peer);
                        if (active === peer) {
                            ui('input').value = '';
                            notice(row.delivery === 'received' ? '' : '不确定有没有送到，请先核对结果。', row.delivery !== 'received');
                        }
                    }
                }
                data = next;
                revision = signature;
                paint();
            }
            // Older rows are a separate cursor page, not part of the latest snapshot.
            if (reload && past===history && past.selected===active && key(past.query.owner)===key(data.owner)) {
                const result=await request(past.query);
                if (!visible || past!==history || past.selected!==active || key(result.owner)!==key(data.owner)) return;
                if (JSON.stringify(result.messages)!==JSON.stringify(past.rows)) {
                    // A receipt update keeps this cursor. An in-flight earlier()
                    // still belongs to it until the user leaves the page.
                    if (result.messages.length) past.rows=result.messages;
                    else history=null;
                    paint();
                }
            }
        } catch (e) { notice(e.message, true); }
        finally {
            listing = false;
            if (again) { again = false; void refresh(); }
            else schedule();
        }
    }

    ui('input').oninput = () => { draft().text = ui('input').value; syncSend(); };
    ui('input').onkeydown = event => {
        if (WeviarUI.sends(event)) {
            event.preventDefault();
            ui('compose').requestSubmit();
        }
    };
    ui('compose').onsubmit = async event => {
        event.preventDefault();
        const to = target();
        if (!to || sending.has(active) || ui('send').disabled) return;
        const selected = active, message = draft();
        const signature = JSON.stringify([message.text,message.files.map(f => f.path)]);
        // 内容没变时重试沿用原来的编号，不会多发一份。
        if (message.attempt?.signature !== signature) message.attempt = {signature,id:id()};
        const update = (text, error = false) => {
            message.notice = text;
            if (selected === active && drafts.get(selected) === message) notice(text, error);
        };
        const focus = ui('input') === document.activeElement || ui('send') === document.activeElement;
        sending.add(selected);
        paint();
        update('');
        try {
            await request(sendBody(to,message,message.attempt.id));
            if (drafts.get(selected) !== message) return;
            update('');
            drafts.delete(selected);
            if (selected === active) { history=null; ui('input').value = ''; }
        } catch (e) {
            update(e.message + ' 内容不变时再点发送，不会重复。', true);
        } finally {
            if (!drafts.has(selected) || drafts.get(selected) === message) {
                sending.delete(selected);
                if (visible && selected === active) {
                    paint(true);
                    if (focus && document.activeElement === document.body) ui('input').focus({preventScroll:true});
                }
                await refresh();
            }
        }
    };
    function folderRow(name, label, open) {
        const row = button('', open, 'opt picker-folder');
        row.append(icon(name), create('span', label, 'grow cut'));
        return row;
    }
    async function browse(path, after = null) {
        if (!validPicker()) return;
        const current = ++browseToken;
        const list = ui('entries');
        if (!after) list.replaceChildren();
        try {
            const result = await request({action:'storage-browse',location:{source:'local',path},after,sort:'name',order:'asc'});
            if (current !== browseToken || !validPicker() || !ui('picker').open) return;
            ui('path').textContent = result.path;
            list.querySelector('.more-files')?.remove();
            if (!after && result.parent != null && result.parent !== result.path)
                list.append(folderRow('up', '上一级', () => browse(result.parent)));
            for (const entry of result.entries) {
                const b = folderRow(entry.directory ? 'folder' : 'file', entry.name, () => {
                    if (!validPicker() || !ui('picker').open) return;
                    if (entry.directory) return browse(entry.path);
                    if (draft().files.length >= 128) { ui('path').textContent = '一条消息最多 128 个附件。'; return; }
                    if (!draft().files.some(f => f.path === entry.path)) draft().files.push(entry);
                    fileChips();
                    closePicker();
                });
                b.disabled = !!entry.path_error || !entry.path;
                list.append(b);
            }
            if (result.next) list.append(btn('加载更多', () => browse(result.path,result.next),'plain more-files'));
        } catch(e) { if (current === browseToken) ui('path').textContent = e.message; }
    }
    ui('attach').onclick = async () => {
        const to = target();
        if (!to || sending.has(active)) return;
        const selected = pickerTarget = {peer:active,connection:to.connection};
        try {
            const {sources} = await request({action:'storage-sources', include_member_clouds:false});
            if (pickerTarget !== selected || !validPicker()) return;
            const local = sources.find(s => s.id === 'local');
            if (!local) return notice('现在读不到本机的文件。', true);
            ui('roots').replaceChildren(btn('主目录', () => browse(local.path)),
                ...(local.roots || []).filter(root => root !== local.path).map(root => btn(root, () => browse(root))));
            ui('picker').showModal();
            ui('path').textContent = '正在读取…';
            await browse(local.path);
        } catch(e) { if (pickerTarget === selected) notice(e.message, true); }
    };
    ui('close').onclick = closePicker;
    ui('picker').oncancel = closePicker;
    ui('picker').addEventListener('close',readVisible);
    ui('refresh').onclick = () => { checks.clear(); refresh(true).then(due); };
    ui('device').onclick = () => { if (target()) selectDevice(target().id); };
    ui('view').querySelector('.list-back').addEventListener('click', event => { event.preventDefault(); ui('view').removeAttribute('data-detail'); });
    function resume(){
        if(listing)return;
        if(revision && Date.now()-refreshedAt<refreshInterval){
            schedule();
            void readVisible();
        }else refresh().then(readVisible);
    }
    document.addEventListener('wevia-connections-invalidated',()=>{refreshedAt=0;});
    document.addEventListener('visibilitychange', () => { if (visible && !document.hidden) resume(); else clearTimeout(timer); });
    return {select(member) {
        history = null;
        wanted = [];
        requested = key(member);
        revision = '';
        // The previous poll may only return "unchanged". The cleared view
        // needs a fresh list immediately when that request settles.
        if (listing) again = true;
        shown = [];
        feed.replaceChildren();
        ui('nav').replaceChildren();
        ui('title').textContent = '消息';
        ui('subtitle').textContent = '';
        ui('subtitle').hidden = true;
        ui('compose').hidden = true;
        ui('view').setAttribute('data-detail', '');
        notice('');
    }, visit(parts) {
        history = null;
        wanted = parts;
        requested = '';
        ui('view').setAttribute('data-detail', '');
        if (revision) paint(true);
    }, visible(value) {
        if (value === visible) return;
        visible = value;
        if (visible) resume();
        else { requested = ''; clearTimeout(timer); closePicker(); }
    }};
}

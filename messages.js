'use strict';

// Presentation and local selection state only. The node owns membership,
// receipts, original IDs, local file references and attachment delivery.
function createMessages(request, reveal) {
    const ui = name => document.getElementById('messages-' + name);
    const el = (tag, text = '', cls = '') => {
        const node = document.createElement(tag);
        node.textContent = text;
        node.className = cls;
        return node;
    };
    const button = (label, action, cls) => {
        const b = el('button', label, cls);
        b.type = 'button';
        b.addEventListener('click', action);
        return b;
    };
    const id = () => crypto.randomUUID().replaceAll('-', '');
    const key = ref => JSON.stringify([ref.endpoint, ref.member, ref.incarnation]);
    const peerOf = m => data.peers.find(p => key(p.member) === key(m.peer));
    const route = peer => ({device:peer.id, connection:peer.connection, owner:data.owner});
    const notice = text => { ui('notice').textContent = text; };
    let data = {peers:[],messages:[]}, active = '', visible = false, timer, checking = false;
    let revision = '', listing = false, again = false, browseToken = 0;
    let requested = '';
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
    function syncSend() {
        const message = draft();
        const bytes = new TextEncoder().encode(message.text).length;
        const max = message.files.length || /^https?:\/\/\S+$/.test(message.text) ? 8192 : 49152;
        const busy = sending.has(active);
        ui('send').disabled = !target() || busy || bytes > max || (!message.text.trim() && !message.files.length);
        ui('send').textContent = busy ? '发送中…' : '发送';
        ui('size').textContent = bytes > max ? '内容超出 ' + (max / 1024) + ' KiB 限制，请缩短或改发文件' :
            message.files.length ? '已选 ' + message.files.length + ' 个附件' : '';
    }
    const draft = () => {
        if (!drafts.has(active)) drafts.set(active, {text:'',files:[]});
        return drafts.get(active);
    };
    const failedReads = new Set(), fileInfo = new Map();
    const feed = ui('feed');
    let shown = [], reading = false;
    const viewing = () => visible && !document.hidden && !ui('picker').open && !ui('view').hidden;
    function inView(element) {
        const box = element.getBoundingClientRect(), area = feed.getBoundingClientRect();
        return element.isConnected && box.width > 0 && Math.min(box.bottom,area.bottom,innerHeight) >
            Math.max(box.top,area.top,0);
    }
    // Only acknowledge an incoming message after its bubble reaches the visible
    // conversation. Recheck on each turn, since the user can switch tabs mid-write.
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
    feed.addEventListener('scroll',readVisible,{passive:true});
    new ResizeObserver(readVisible).observe(feed);
    const fileKey = (m,i) => JSON.stringify([key(data.owner),key(m.peer),m.id,i,peerOf(m)?.connection]);
    const fileLabel = (m,i) => m.files?.[i]?.name || fileInfo.get(fileKey(m,i))?.name ||
        (m.item.files.length > 1 ? '文件 ' + (i+1) + ' · ' : '') + '文件名暂不可用';
    function summary(m) {
        if (m.item.kind !== 'files') return m.item.text || m.item.url;
        const n = m.item.files.length;
        const name = m.files?.[0]?.name || fileInfo.get(fileKey(m,0))?.name;
        return name ? '[文件] ' + name + (n > 1 ? ' 等 ' + n + ' 项' : '') : state(m);
    }
    // Old failed preflights have an opaque ObjectRef but no task metadata.
    // Look up metadata only on demand; never turn it into a path or re-send.
    async function lookup(m,i,ref,peer,control) {
        const token = fileKey(m,i);
        control.disabled = true;
        control.textContent = '查询中…';
        try {
            const info = await request({action:'storage-file-info',location:{
                source:'peer/'+peer.id,connection:peer.connection,object:ref}});
            if (token !== fileKey(m,i) || !visible || key(m.peer) !== active) return;
            if (!info.name || info.directory || info.version !== ref.version)
                throw Error('文件版本已变化，请向发送方确认。');
            fileInfo.set(token,{name:info.name,size:info.size});
            paint();
        } catch (e) {
            if (control.isConnected && visible && active === key(m.peer)) notice(e.message || '暂时无法获取文件名。');
        } finally {
            control.disabled = false;
            control.textContent = '查询文件名';
        }
    }
    function drawFiles(bubble,m) {
        m.item.files.forEach((ref,i) => {
            const file = m.files?.[i] || {};
            const name = fileLabel(m,i);
            const line = el('div','','msg-file');
            const filename = el('strong', name);
            filename.dir = 'auto';
            line.append(filename);
            const size = file.size ?? fileInfo.get(fileKey(m,i))?.size;
            if (Number.isFinite(size) && size >= 0) line.append(el('small',size < 1024 ? size + ' B' :
                size < 1048576 ? (size/1024).toFixed(1) + ' KB' : (size/1048576).toFixed(1) + ' MB'));
            if (file.folder) line.append(button('打开目录', () => reveal(file.folder)), button('复制位置', () => copy(file.folder)));
            else if (m.incoming) {
                const peer = peerOf(m);
                if (m.item.files.length > 1) line.append(el('small',
                    ({running:'接收中',pending:'待接收',complete:'已保存',cancelled:'已取消'})[file.phase] || '未接收'));
                if (!file.name && !fileInfo.has(fileKey(m,i)) && peer?.phone && ref.owner &&
                        key(ref.owner) === key(peer.member) && ref.version) {
                    const info = button('查询文件名', () => lookup(m,i,ref,peer,info));
                    line.append(info);
                }
            }
            bubble.append(line);
        });
    }
    function state(m) {
        if (m.delivery !== 'received') return '结果未知';
        if (m.item.kind !== 'files') return m.incoming ? (m.read ? '已读' : '未读') : (m.read ? '对端已读' : '已送达');
        if (m.attachment === 'interrupted') {
            const saved = m.files?.filter(file=>file.folder).length || 0;
            return saved ? '接收中断 · 已保存 ' + saved + '/' + m.item.files.length : m.incoming ? '接收中断 · 未保存' : '对端接收中断';
        }
        return {pending:'准备接收',receiving:'附件接收中',
            complete:m.incoming?'已保存':m.read?'对端已保存 · 已读':'对端已保存'}[m.attachment] || '仅确认消息';
    }
    function fileChips() {
        ui('files').replaceChildren(...draft().files.map((file, index) => button(file.name + '  ×', () => {
            if (sending.has(active)) return;
            draft().files.splice(index, 1);
            fileChips();
        })));
        syncSend();
    }
    function paint(scroll = false) {
        const groups = new Map(data.peers.map(p => [key(p.member), {name:p.name, peer:p, rows:[]}]));
        for (const row of data.messages) {
            const k = key(row.peer);
            if (!groups.has(k)) groups.set(k, {name:'历史设备 · ' + row.peer.endpoint.slice(0,8), rows:[]});
            groups.get(k).rows.push(row);
        }
        const sorted = [...groups.entries()].sort((a,b) => (b[1].rows.at(-1)?.time || 0) - (a[1].rows.at(-1)?.time || 0));
        const previous = active;
        // A device shortcut must never select (and auto-read) a different
        // conversation when the original member retired during navigation.
        if (requested) active = requested;
        else if (!groups.has(active)) active = sorted[0]?.[0] || '';
        if (pickerTarget && !validPicker()) closePicker();
        ui('warning').textContent = data.skipped ? '有 ' + data.skipped + ' 条消息记录无法读取，原文件已保留。' : '';
        const rail = ui('nav');
        rail.replaceChildren(el('div','设备会话','rail-heading'));
        for (const [k, group] of sorted) {
            const pick = button('', () => {
                if (active === k) return;
                closePicker();
                requested = '';
                active = k;
                notice(draft().notice || '');
                ui('input').value = draft().text;
                paint(true);
            }, 'msg-peer');
            pick.setAttribute('aria-pressed', String(k === active));
            const last = group.rows.at(-1);
            const unread = group.rows.filter(m => m.incoming && !m.read).length;
            pick.append(el('strong',group.name),el('small',last ? summary(last) : '还没有消息'));
            if (unread) pick.append(el('span',String(unread),'msg-unread'));
            rail.append(pick);
        }
        const current = groups.get(active);
        const enabled = !!current?.peer && data.enabled;
        ui('title').textContent = current?.name || '消息';
        ui('subtitle').textContent = !data.enabled ? '请在本机设置中启用手机接入' :
            !current ? (requested ? '这台手机的会话暂不可用' : '等待启用原生接入的设备') : !enabled ? '只读历史记录' :
            (current.peer.phone ? 'Android' : '电脑') + ' · ' + current.peer.id.slice(0,10);
        ui('compose').hidden = !enabled;
        ui('input').disabled = ui('attach').disabled = ui('send').disabled = sending.has(active);
        if (previous !== active) {
            notice(draft().notice || '');
            ui('input').value = draft().text;
        }
        fileChips();
        shown = [];
        const bottom = feed.scrollHeight - feed.scrollTop - feed.clientHeight < 60;
        const top = feed.scrollTop;
        feed.replaceChildren();
        if (!current?.rows.length) {
            const empty = el('div','','msg-empty');
            empty.append(el('strong',current ? '发送第一条消息' : '暂无设备会话'),
                el('p',current ? '可以发文字、链接，或选择本机文件。' : '在设备页连接已启用原生接入的成员。'));
            feed.append(empty);
        }
        for (const m of current?.rows || []) {
            const row = el('article','',m.incoming ? 'msg-row' : 'msg-row mine');
            const bubble = el('div','','msg-bubble');
            if (m.item.text) bubble.append(el('p',m.item.text));
            if (m.item.url) {
                const link = el('a',m.item.url);
                if (/^https?:\/\/[^\s]+$/i.test(m.item.url)) {
                    link.href = m.item.url;
                    link.target = '_blank';
                    link.rel = 'noopener noreferrer';
                }
                bubble.append(link);
            }
            if (m.item.kind === 'files') drawFiles(bubble,m);
            const meta = el('div','','msg-meta');
            meta.append(el('span',new Date(m.time).toLocaleString('zh-CN',{month:'numeric',day:'numeric',hour:'2-digit',minute:'2-digit'}) + ' · ' + state(m)));
            if (m.item.text || m.item.url) meta.append(button('复制',() => copy(m.item.text || m.item.url)));
            if (m.incoming && !m.read) {
                shown.push({m,bubble});
                if (failedReads.has(m.id)) meta.append(button('重试标为已读', () => {
                    failedReads.delete(m.id);
                    readVisible();
                }));
            }
            if (!m.incoming && current.peer && (!m.read || (m.item.kind === 'files' && m.attachment !== 'complete')))
                meta.append(button('查回执', () => receipt(m,true)));
            row.append(bubble,meta);
            feed.append(row);
        }
        feed.scrollTop = scroll || previous !== active || bottom ? feed.scrollHeight : top;
        void readVisible();
    }
    async function copy(text) {
        try { await navigator.clipboard.writeText(text); notice('已复制'); }
        catch { notice('复制失败，可选中文字手动复制。'); }
    }
    async function receipt(m, manual) {
        if (checking || !peerOf(m)) return;
        checking = true;
        try {
            await request({action:'messages-receipt',...route(peerOf(m)),request_id:m.id});
            if (manual) notice('原回执已更新');
            await refresh();
        } catch (e) { if (manual) notice(e.message); }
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
        }, 4500);
    }
    async function refresh() {
        if (!visible || document.hidden) return;
        if (listing) { again = true; return; }
        listing = true;
        try {
            const next = await request({action:'messages-list'});
            if (!visible) return;
            const signature = JSON.stringify(next);
            if (signature !== revision) {
                if (data.owner && (!next.owner || key(data.owner) !== key(next.owner))) {
                    closePicker();
                    drafts.clear();
                    checks.clear();
                    failedReads.clear();
                    fileInfo.clear();
                    sending.clear();
                    active = '';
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
                            notice(row.delivery === 'received' ? '' : '已保留发送记录，请查询原回执。');
                        }
                    }
                }
                data = next;
                revision = signature;
                paint();
            }
        } catch (e) { notice(e.message); }
        finally {
            listing = false;
            if (again) { again = false; void refresh(); }
            else schedule();
        }
    }

    ui('input').oninput = () => { draft().text = ui('input').value; syncSend(); };
    ui('input').onkeydown = event => {
        if (event.key === 'Enter' && (event.ctrlKey || event.metaKey) && !event.isComposing) {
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
        // Retrying the same unconfirmed draft must hit the original journal slot.
        if (message.attempt?.signature !== signature) message.attempt = {signature,id:id()};
        const update = text => {
            message.notice = text;
            if (selected === active && drafts.get(selected) === message) notice(text);
        };
        const focus = ui('input') === document.activeElement || ui('send') === document.activeElement;
        sending.add(selected);
        paint();
        update('正在发送…');
        try {
            await request({action:'messages-send',...route(to),request_id:message.attempt.id,text:message.text,
                files:message.files.map(f => ({source:'local',path:f.path}))});
            if (drafts.get(selected) !== message) return;
            update('');
            drafts.delete(selected);
            if (selected === active) ui('input').value = '';
        } catch (e) {
            update(e.message + ' 请先核对发送记录。');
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
    async function browse(path, after = null) {
        if (!validPicker()) return;
        const current = ++browseToken;
        const list = ui('entries');
        if (!after) list.replaceChildren();
        try {
            const result = await request({action:'storage-browse',location:{source:'local',path},after,sort:'name',order:'asc'});
            if (current !== browseToken || !validPicker() || !ui('picker').open) return;
            ui('path').textContent = result.path;
            list.querySelector('.more')?.remove();
            if (!after && result.parent != null && result.parent !== result.path)
                list.append(button('↑ 上一级', () => browse(result.parent)));
            for (const entry of result.entries) {
                const b = button((entry.directory ? '▸  ' : '') + entry.name, () => {
                    if (!validPicker() || !ui('picker').open) return;
                    if (entry.directory) return browse(entry.path);
                    if (draft().files.length >= 128) { ui('path').textContent = '单条消息最多添加 128 个附件。'; return; }
                    if (!draft().files.some(f => f.path === entry.path)) draft().files.push(entry);
                    fileChips();
                    closePicker();
                });
                b.disabled = !!entry.path_error || !entry.path;
                list.append(b);
            }
            if (result.next) list.append(button('加载更多', () => browse(result.path,result.next),'more'));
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
            if (!local) return notice('本机存储不可用。');
            ui('roots').replaceChildren(button('主目录', () => browse(local.path)),
                ...(local.roots || []).filter(root => root !== local.path).map(root => button(root, () => browse(root))));
            ui('picker').showModal();
            ui('path').textContent = '正在读取目录…';
            await browse(local.path);
        } catch(e) { if (pickerTarget === selected) notice(e.message); }
    };
    ui('close').onclick = closePicker;
    ui('picker').oncancel = closePicker;
    ui('picker').addEventListener('close',readVisible);
    ui('refresh').onclick = () => { checks.clear(); refresh().then(due); };
    document.addEventListener('visibilitychange', () => { if (visible && !document.hidden) refresh().then(readVisible); else clearTimeout(timer); });
    return {select(member) {
        requested = key(member);
        revision = '';
        shown = [];
        feed.replaceChildren();
        ui('nav').replaceChildren();
        ui('title').textContent = '消息';
        ui('subtitle').textContent = '正在打开会话…';
        ui('compose').hidden = true;
        notice('');
    }, visible(value) {
        if (value === visible) return;
        visible = value;
        if (visible) { checks.clear(); failedReads.clear(); refresh().then(readVisible); }
        else { requested = ''; clearTimeout(timer); closePicker(); }
    }};
}

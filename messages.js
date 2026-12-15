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
    const summary = m => m.item.text || m.item.url || m.files?.[0]?.name || '文件附件';
    function state(m) {
        if (m.delivery !== 'received') return '结果未知';
        if (m.item.kind !== 'files') return m.incoming ? (m.read ? '已读' : '未读') : (m.read ? '对端已读' : '已送达');
        return {pending:'准备接收',receiving:'附件接收中',interrupted:'附件未完成',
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
        if (!groups.has(active)) active = sorted[0]?.[0] || '';
        if (pickerTarget && !validPicker()) closePicker();
        ui('warning').textContent = data.skipped ? '有 ' + data.skipped + ' 条消息记录无法读取，原文件已保留。' : '';
        const rail = ui('nav');
        rail.replaceChildren(el('div','设备会话','rail-heading'));
        for (const [k, group] of sorted) {
            const pick = button('', () => {
                if (active === k) return;
                closePicker();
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
            !current ? '等待启用原生接入的设备' : !enabled ? '只读历史记录' :
            (current.peer.phone ? 'Android' : '电脑') + ' · ' + current.peer.id.slice(0,10);
        ui('compose').hidden = !enabled;
        ui('input').disabled = ui('attach').disabled = ui('send').disabled = sending.has(active);
        if (previous !== active) {
            notice(draft().notice || '');
            ui('input').value = draft().text;
        }
        fileChips();
        const feed = ui('feed');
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
            if (m.item.kind === 'files' && !m.files?.length) bubble.append(el('strong',m.item.files.length + ' 个附件'));
            for (const file of m.files || []) {
                const fileRow = el('div','','msg-file');
                fileRow.append(el('strong',file.name || '文件'));
                if (file.folder) fileRow.append(button('打开目录', () => reveal(file.folder)),
                    button('复制位置', () => copy(file.folder)));
                bubble.append(fileRow);
            }
            const meta = el('div','','msg-meta');
            meta.append(el('span',new Date(m.time).toLocaleString('zh-CN',{month:'numeric',day:'numeric',hour:'2-digit',minute:'2-digit'}) + ' · ' + state(m)));
            if (m.item.text || m.item.url) meta.append(button('复制',() => copy(m.item.text || m.item.url)));
            if (m.incoming && !m.read) meta.append(button('标为已读', async () => {
                try {
                    await request({action:'messages-read', owner:data.owner, item_id:m.id, request_id:id()});
                    refresh();
                } catch (e) { notice(e.message); }
            }));
            if (!m.incoming && current.peer && (!m.read || (m.item.kind === 'files' && m.attachment !== 'complete')))
                meta.append(button('查回执', () => receipt(m,true)));
            row.append(bubble,meta);
            feed.append(row);
        }
        feed.scrollTop = scroll || previous !== active || bottom ? feed.scrollHeight : top;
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
            const {sources} = await request({action:'storage-sources'});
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
    ui('refresh').onclick = () => { checks.clear(); refresh().then(due); };
    document.addEventListener('visibilitychange', () => { if (visible && !document.hidden) refresh(); else clearTimeout(timer); });
    return {visible(value) {
        if (value === visible) return;
        visible = value;
        if (visible) { checks.clear(); refresh(); }
        else { clearTimeout(timer); closePicker(); }
    }};
}

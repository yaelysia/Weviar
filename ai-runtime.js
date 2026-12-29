'use strict';

// 中控。首页、会话页和侧栏共用一份会话数据；会话页和侧栏用同一个对话部件，同一时间只出现在一处。
const activeProfile = data => WeviarUI.rowsById(data?.profiles).get(data?.effective || data?.active);
const weviarHome = (() => {
    const {make, icon, state: badge} = WeviarUI;
    const by = id => document.getElementById(id);
    const RECENT = 4;
    const runStates = {Running: ['处理中', 'busy'], WaitingModel: ['处理中', 'busy'], WaitingTool: ['处理中', 'busy'], Recovering: ['处理中', 'busy'],
        WaitingUser: ['等你确认', 'warn'], Paused: ['已暂停', 'none'],
        Completed: ['已完成', 'none'], Cancelled: ['已停止', 'none'], Failed: ['失败', 'error']};
    const active = state => runStates[state]?.[1] === 'busy';
    const ended = state => ['Completed', 'Cancelled', 'Failed'].includes(state);
    // 能力目录里的说明是写给 Agent 看的，常用操作在这里换成短句，其余取说明的第一句。
    const verbs = {'agent.claude.state': '查看 Claude 会话状态', 'device.directory.list': '查看设备列表', 'device.directory.get': '查看设备状态', 'system.resources.get': '读取资源数据',
        'storage.source.list': '查看有哪些位置', 'storage.directory.browse': '浏览文件夹', 'storage.file.info': '查看文件信息', 'storage.file.read': '读取文件',
        'storage.directory.create': '新建文件夹', 'storage.transfer.start': '复制文件', 'storage.transfer.list': '查看复制任务', 'storage.transfer.results': '查看复制结果',
        'storage.transfer.cancel': '停止复制', 'storage.transfer.log': '查看复制日志', 'storage.cloud.capacity': '查看云盘容量', 'storage.cloud.summary': '查看云盘用量', 'storage.cloud.set_policy': '修改云盘限额',
        'project.workspace.list': '查看项目', 'project.workspace.get': '查看项目目录', 'project.workspace.create': '新建项目', 'project.workspace.rename': '重命名项目', 'project.workspace.remove': '删除项目登记',
        'project.directory.add': '给项目添加目录', 'project.directory.update': '修改项目目录', 'project.directory.remove': '移除项目目录', 'project.agent.sessions': '查看项目里的会话',
        'terminal.command.run': '运行命令', 'terminal.background.start': '在后台运行命令', 'terminal.session.list': '查看终端', 'terminal.shells.list': '查看可用的终端', 'terminal.session.create': '新建终端',
        'terminal.session.read': '查看终端内容', 'terminal.session.write': '在终端里输入', 'terminal.session.close': '结束终端',
        'task.record.list': '查看任务', 'task.record.get': '查看任务进度', 'task.record.output': '读取任务输出', 'task.record.cancel': '停止任务', 'task.record.respond': '回答 Codex 的问题',
        'agent.provider.list': '查看可用的 Agent', 'agent.codex.devices': '查看可用的 Codex', 'agent.codex.sessions': '查找 Codex 会话', 'agent.codex.history': '读取 Codex 会话', 'agent.codex.limits': '查看 Codex 额度',
        'agent.codex.models': '查看 Codex 模型', 'agent.codex.submit': '让 Codex 做事', 'agent.claude.project_open': '打开 Claude Code 会话', 'agent.claude.send_with_attachments': '给 Claude Code 发消息',
        'device.lifecycle.status': '查看织域状态', 'device.lifecycle.rename': '重命名设备', 'device.lifecycle.exit': '停止织域服务', 'device.update.install': '更新织域', 'device.update.restart': '重启织域服务',
        'system.environment.get': '查看开发环境', 'system.process.list': '查看进程', 'system.process.terminate': '结束进程', 'system.power.shutdown': '关机', 'system.power.reboot': '重启设备', 'system.power.suspend': '让设备休眠', 'system.power.wake': '唤醒设备',
        'content.item.send': '发送消息', 'android.control.open': '开始控制手机', 'android.control.close': '停止控制手机', 'android.screen.inspect': '查看手机屏幕', 'android.input.execute': '操作手机',
        'event.github.watch': '监听 GitHub 事件', 'panel.local.mesh-accept': '接纳设备', 'panel.local.mesh-retire': '把设备移出织域', 'panel.local.mesh-leave': '让本机退出织域', 'panel.local.mesh-create': '创建织域', 'panel.local.mesh-join-request': '生成申请码'};
    // 运行时写入的状态说明。空字符串表示卡片里已经写明，不再重复。
    const statusNotes = {'已登记等待条件，期间不调用模型': '', '等待条件已触发，继续执行': '条件已经满足，接着做', '时间已到，继续执行': '时间到了，接着做', '等待已到期，继续执行': '等待到期了，接着做', '用户已停止': '你停止了这件事',
        '停止后续操作，等待已提交操作的回执': '已停止后面的操作，正在等已经提交的那一步返回结果', '已按当前授权重新登记原等待条件': '已按现在的权限继续等待',
        '已取消等待': '取消了一条等待', '已开始跟踪指定会话，结束、异常或需要输入时会通知你': '开始跟踪会话，结束、异常或需要输入时会通知你',
        '已学习一条记忆，可在「记忆」中修改': '记住了一件事，可以在「记忆」里修改', '推理连接中断，从已确认进度切换推理设备': '推理中断，换一台设备从已确认的进度继续'};
    const helpers = {find_sessions:'查找运行中的项目会话', watch_session:'跟踪会话', inspect_device:'查看设备概况和任务', inspect_agent:'检查 Agent 和会话', refresh_agent:'重新检测并验证会话', 'panel.local.detect-claude':'重新检测本机 Claude Code', wait_for_event: '等待条件', remember: '记住一件事', recall: '查找记忆', read_result: '读取较长的结果', list_capabilities: '查找可用的操作', describe_capability: '查看操作说明', call_capability: '调用操作'};

    let request = null, supported = false, settings = null, sessions = [], reading = null, timer = null, lastTasks = 0;
    const details = new Map();
    const call = (op, args = {}) => request({action: 'weviar-ai', op, ...args});
    const revision = () => settings?.runtime_revision ?? settings?.revision;
    const profile = () => activeProfile(settings);
    const ready = () => supported && Boolean(profile()?.model);
    const catalog = () => settings?.catalog || [];
    const localId = id => !id || id === 'local' || id === selfId() ? LOCAL : id;
    const capability = name => catalog().find(row => row.id === name || row.direct_tool === name);
    function verb(name) {
        const row = capability(name);
        return verbs[row?.id || name] || helpers[name] || row?.description.split(/[。，；.;]/)[0].slice(0, 24) || name;
    }

    /* 一次操作的内容。界面只挑主要的参数显示，完整参数始终可以展开。 */
    function describe(token) {
        const raw = token?.call?.function || {};
        let args = {}, pretty = raw.arguments || '';
        try {
            const parsed = JSON.parse(pretty);
            args = parsed || {};
            pretty = JSON.stringify(parsed, null, 2);
        } catch { /* 原文照样能展开看。 */ }
        const generic = raw.name === 'call_capability', name = generic ? args.id || token.operation : token.operation || raw.name;
        const input = (generic ? args.arguments : args) || {};
        const place = at => at && [deviceName(localId(String(at.source || '').replace(/^peer\//, '').replace(/^local$/, ''))), at.path].filter(Boolean).join(' 的 ');
        const command = Array.isArray(input.command) ? input.command.join(' ') : input.command;
        const main = command || (input.source && input.destination ? '从 ' + place(input.source) + '\n到 ' + place(input.destination) : '')
            || input.task || input.prompt || input.text || input.message || input.path || input.name || '';
        const at = input.device || input.device_id || input.endpoint || input.owner_device || input.task?.owner_device;
        return {name, label: verb(name), device: at ? localId(at) : '',
            inline: name === 'terminal.command.run' && typeof input.device === 'string' && input.device
                && typeof input.command === 'string' && Object.keys(input).every(k=>k==='command'||k==='device')
                && (!generic || Object.keys(args).every(k=>k==='id'||k==='arguments')),
            main: typeof main === 'string' ? main : JSON.stringify(main), directory: input.cwd || input.workspace || input.working_directory || '', raw: pretty};
    }

    function involved(data, approval) {
        const ids = [], add = id => { if (id && !ids.includes(id)) ids.push(id); };
        for (const event of data?.events || []) {
            const device = event.receipt?.task?.owner_device || event.device;
            if (device) add(localId(device));
        }
        add(approval?.device);
        if (data?.uncertain) add(describe(data.uncertain).device);
        for (const wait of data?.waits || []) {
            const condition = wait?.condition;
            if (condition?.device) add(localId(condition.device));
            if (condition?.task?.owner_device) add(localId(condition.task.owner_device));
        }
        return ids.filter(id => id === LOCAL || devices.has(id));
    }

    function waitingIssue(data) {
        if (data?.waiting_problem) return true;
        const current = revision();
        return (data?.waits || []).some(wait => Boolean(wait?.problem) || (current && wait?.revision !== current));
    }
    function stateOf(data) {
        if (data?.state === 'Paused' && data.uncertain) return ['待核对', 'warn'];
        const idle = data?.state === 'Completed' || data?.state === 'Cancelled';
        if (idle && waitingIssue(data)) return ['需要核对', 'warn'];
        if (idle && (data?.waits?.length || data?.waiting > 0)) return ['跟踪中', 'busy'];
        return runStates[data?.state] || ['', 'none'];
    }

    let pastLimit = 20, hasOlder = false;
    const inflight = new Map();
    function readDetail(id) {
        if (inflight.has(id)) return inflight.get(id);
        const previous = details.get(id);
        const cursor = previous?.version ? {known_version:previous.version, after:previous.events.length} : {};
        const pending = call('get', {session:id, ...cursor}).then(result => {
            if (inflight.get(id) !== pending) return inflight.get(id) || details.get(id) || readDetail(id);
            const value = result.same
                ? result.draft === previous.draft ? previous : {...previous,draft:result.draft}
                : result.after ? {...result,events:previous.events.concat(result.events)} : result;
            details.set(id,value);
            return value;
        }).finally(() => { if (inflight.get(id) === pending) inflight.delete(id); });
        inflight.set(id, pending);
        return pending;
    }

    async function decide(op, id, token) {
        const data = await call(op, {session: id, ticket: token.ticket, revision: revision()});
        inflight.delete(id);
        details.delete(id);
        if (reading) await reading;
        await sync();
        return data;
    }

    async function listSessions() {
        let page = await call('list'), closed = 0, older = false;
        const version = page.revision, rows = [];
        // Once there is enough history, use the open-session index for the remaining pages.
        for (;;) {
            rows.push(...page.sessions);
            if (!page.next) return {rows, version, older};
            if (!older) {
                for (const row of page.sessions) if (ended(row.state)) closed++;
                older = closed >= pastLimit + RECENT;
            }
            page = await call('list', older ? {before:page.next, open:true} : {before:page.next});
        }
    }

    function sync() {
        if (!supported || reading) return reading || Promise.resolve();
        reading = (async () => {
            const {rows, version, older} = await listSessions();
            if (version && settings && settings.revision !== version) {
                const previous = settings, next = await call('settings');
                if (settings === previous) {
                    settings = next;
                    weviarAiSettings.receive(next);
                }
            }
            sessions = rows;
            hasOlder = older;
            const wanted = rows.filter((row, i) => i < RECENT || !ended(row.state)).slice(0,12)
                .filter(row => row.id !== talkPart?.current || !talkPart?.host)
                .filter(row => !row.version || details.get(row.id)?.version !== row.version);
            await Promise.all(wanted.map(async row => {
                try { await readDetail(row.id); } catch { /* 下一轮再读。 */ }
            }));
        })().catch(() => { /* 连接中断由外壳提示，这里保留上次的内容。 */ }).finally(() => { reading = null; });
        return reading.then(() => { refresh(); talkPart?.observe(); });
    }

    // 各台设备上的 Codex 和 Claude Code。只在首页可见时读取，读到后由会话页通知这里重画。
    // 各台设备上的任务。首页 15 秒读一次，其他页面一分钟一次，导航里的件数在哪一页都一样。
    function syncTasks() {
        if (typeof nodeManagement === 'undefined' || Date.now() - lastTasks < (visible() ? 15000 : 60000)) return;
        lastTasks = Date.now();
        agentsView().refreshActive();
    }
    const outside = () => typeof agentPage === 'undefined' || !agentPage ? [] : agentPage.overview();
    // 中控派出去的任务，在会话页标明是从哪件事发起的。
    const origin = task => task && [...details].find(([, data]) => data.events?.some(event => event.receipt?.task?.id === task))?.[0];

    const visible = () => layout.active === HOME && !layout.run;
    function schedule() {
        clearTimeout(timer);
        const quick = visible() || talkPart?.host || sessions.some(row => active(row.state));
        timer = setTimeout(async () => {
            if (!document.hidden) {
                await sync();
                syncTasks();
            }
            schedule();
        }, quick ? 4000 : 15000);
    }

    /* 导航里的一句话 */
    const waiting = (agents = outside()) => sessions.filter(row => row.state === 'WaitingUser'
        || row.state === 'Paused' && (row.uncertain || details.get(row.id)?.uncertain)).length
        + agents.filter(row => row.state?.[1] === 'warn').length;
    function line(agents) {
        const count = waiting(agents), busy = sessions.filter(row => active(row.state)).length;
        setText('ai-line', !supported ? '查看设备和进度' : count ? count + ' 件事等你确认' : busy ? '正在处理 ' + busy + ' 件事'
            : settings && !ready() ? (settings.profiles.some(p=>p.share) ? '请选择模型' : '还没有设置模型') : '随时可以交代');
        by('command-query').placeholder = ready() ? '交给中控，或搜索设备和操作' : '搜索页面、设备和操作';
        return count;
    }

    /* 首页 */
    function things(agents) {
        const rows = [];
        sessions.forEach((row, i) => {
            if (i >= RECENT && ended(row.state)) return;
            const cached = details.get(row.id);
            const data = !row.version || row.version === cached?.version ? cached : null;
            const token = data?.approval, what = token && describe(token);
            const on = involved(data, what);
            const stateData = data ? {...data, waiting: row.waiting, waiting_problem: row.waiting_problem, waits: undefined} : row;
            rows.push({key: 'ai/' + row.id, ai: true, title: row.title, href: '#/run/' + row.id, state: stateOf(stateData), on: on.length ? on : [LOCAL], open: !ended(row.state),
                note: what ? '中控想' + what.label : data?.waits?.length ? waitTitle(data.waits[0]) : '中控',
                ask: token && {id: row.id, token, what}});
        });
        for (const row of agents) rows.push({key: 'session/' + row.key, title: row.title || '没有标题的会话', href: row.href, state: row.state || ['已完成', 'none'], on: [row.device],
            open: Boolean(row.state), note: [row.label, WeviarUI.when(row.time)].filter(Boolean).join('，'), waiting: row.state?.[0] === '等你确认'});
        // 首页只留一天内结束的复制，最多三项，更早的在「后台活动」里。
        let past = 0;
        for (const job of transferJobs()) {
            if (job.phase !== 'running' && job.phase !== 'queued' && (Date.now() / 1000 - (job.created ?? Infinity) > 86400 || ++past > 3)) continue;
            const ends = transferEnds(job).filter(id => id === LOCAL || devices.has(id));
            rows.push({key: 'copy/' + (job.owner_device || '') + job.id, title: '复制 ' + job.name, run: () => storageView.openActivity?.(), state: transferState(job), on: [...new Set(ends)], ends,
                open: job.phase === 'running' || job.phase === 'queued', job, note: transferNote(job)});
        }
        const rank = row => row.ask || row.waiting ? 0 : row.state[1] === 'warn' ? 1 : row.open ? 2 : 3;
        return rows.sort((a, b) => rank(a) - rank(b)).slice(0, 12);
    }

    // 超过 8 台时只画正在做事的和在线的，其余在「全部设备」里看。
    function columns(rows) {
        const all = deviceRows().map(row => row.id);
        if (all.length <= 8) return all;
        const busy = new Set(rows.flatMap(row => row.on));
        const priority = id => busy.has(id) ? 0 : deviceState(id).tone === 'good' ? 1 : 2;
        const ranked = all.map(id => ({id, rank: priority(id)})).sort((a, b) => a.rank - b.rank);
        const kept = new Set(ranked.slice(0, 8).map(row => row.id));
        return all.filter(id => kept.has(id));
    }

    function facts(id) {
        const sample = resourceSample(id), current = id === LOCAL || fresh(findPeer(id));
        if (!sample || !current || staleResource(sample)) return [];
        const disk = fullestDisk(sample), gpu = [...(sample.gpus || [])].sort((a, b) => (b.memory?.available || 0) - (a.memory?.available || 0))[0];
        return [sample.memory?.available != null && '内存剩 ' + resourceBytes(sample.memory.available), gpu ? '显存剩 ' + resourceBytes(gpu.memory?.available)
            : disk && nearlyFull(disk) ? disk.path + ' 剩 ' + resourceBytes(disk.available) : ''].filter(Boolean);
    }

    const tint = (node, id) => { node.style.setProperty('--c', WeviarUI.color(colorKey(id))); return node; };
    function weft(row, at) {
        const cols = row.on.filter(id => at.has(id)).map(id => at.get(id)).sort((a, b) => a - b);
        const label = make('div', 'weft-label'), title = row.href ? link(row.href, 'cut', create('b', row.title)) : button('', row.run, 'cut');
        if (!row.href) title.append(create('b', row.title));
        title.title = row.title;
        title.dataset.key = row.key;
        const note = create('p', row.note, 'sub cut weft-note');
        const names = make('p', 'weft-devs', create('span', '涉及的设备：', 'sr'), ...row.on.map(id => deviceTag(id)));
        label.append(title, note, names);
        if (row.ask) label.append(...askInline(row.ask));
        const drawing = make('span', 'weft-lines');
        drawing.setAttribute('aria-hidden', 'true');
        if (cols.length) {
            const [first, end] = [cols[0], cols.at(-1)], stop = row.job ? first : end;
            const pick = create('i', '', 'pick');
            pick.style.gridColumn = '2/' + (stop + 1);
            pick.style.marginRight = 'calc(50%/' + (stop - 1) + ')';
            pick.toggleAttribute('data-ai', Boolean(row.ai));
            drawing.append(pick);
            if (row.job && end > first) {
                const strand = tint(make('span', 'strand', make('i')), row.ends[0]);
                strand.dataset.job = row.key;
                strand.style.gridColumn = first + '/' + (end + 1);
                strand.style.marginInline = 'calc(50%/' + (end - first + 1) + ')';
                strand.toggleAttribute('data-rev', at.get(row.ends[0]) > at.get(row.ends[1]));
                drawing.append(strand);
            }
            for (const id of row.on) if (at.has(id)) {
                const knot = tint(create('i', '', 'knot'), id);
                knot.style.gridColumn = String(at.get(id));
                knot.toggleAttribute('data-open', row.open);
                drawing.append(knot);
            }
        }
        const node = make('div', 'weft', label, drawing, row.state[0] ? badge(...row.state) : null);
        node.dataset.row = row.key;
        return node;
    }

    function drawWeave(agents) {
        const rows = things(agents), ids = columns(rows), at = new Map(ids.map((id, i) => [id, i + 2]));
        // 进度、速度和资源数字单独更新，结构不变就不重画，正在点的按钮不会被换掉。
        const shape = [ids.map(id => [id, deviceName(id)]), rows.map(({key, title, state, on, open, ask, href}) => [key, title, state, on, open, ask?.token.ticket, href])];
        updateList('home-weave', shape, () => {
            const heads = ids.map(id => {
                const head = link('#/devices/' + id, 'warp-head', create('b', deviceName(id), 'cut'), make('span', 'warp-state'), make('span', 'warp-facts meta'));
                head.dataset.key = 'warp/' + id;
                return head;
            });
            const warps = make('div', 'warps', ...ids.map((id, i) => { const warp = tint(make('i'), id); warp.style.gridColumn = String(i + 2); return warp; }));
            warps.setAttribute('aria-hidden', 'true');
            const section = make('section', 'weave', make('div', 'weave-head', create('span', rows.length ? '横线是事情，竖线是设备，做完的打实结' : '竖线是设备，交代的事会织成横线', 'meta'), ...heads, make('span')),
                make('div', 'weave-body', warps, ...rows.map(row => weft(row, at)), rows.length ? null : create('p', '现在没有进行中的事。', 'sub weave-empty')));
            section.style.setProperty('--n', String(ids.length));
            section.setAttribute('aria-label', '正在进行的事和涉及的设备');
            return [section];
        });
        const root = by('home-weave');
        const heads = root.querySelectorAll('.warp-head'), warps = root.querySelectorAll('.warps>i');
        ids.forEach((id, i) => {
            const head = heads[i], {label, tone} = deviceState(id);
            if (!head) return;
            const old = head.children[1].firstElementChild;
            if (old?.textContent !== label || old.dataset.tone !== tone) head.children[1].replaceChildren(badge(label, tone));
            const text = facts(id).join('\n');
            if (head.children[2].textContent !== text) head.children[2].textContent = text;
            warps[i].toggleAttribute('data-off', tone !== 'good');
        });
        for (const row of rows) {
            const node = root.querySelector('[data-row="' + CSS.escape(row.key) + '"]'), note = node?.querySelector('.weft-note');
            if (note && note.textContent !== row.note) note.textContent = row.note;
            node?.querySelector('.strand')?.style.setProperty('--p', String(row.job ? transferRatio(row.job) : 0));
        }
        return new Set(rows.map(row => row.key));
    }

    // Model choice is independent of editing a service or granting it local tools.
    let modelBusy = false, choiceSignature = '';
    function showModels() {
        const rows = settings?.profiles || [], selected = profile(), choice = by('home-select');
        const origin = p => p.share && p.share.role !== 'owner'
            ? settings.members?.find(member=>member.key===p.share.owner)?.name || '共享设备' : '本机';
        const showChoice = rows.length>1 || (!selected && rows.some(p=>p.share && p.share.role !== 'owner'));
        const signature = JSON.stringify(rows.map(p=>[p.id,p.name,p.model,origin(p)]));
        if (signature !== choiceSignature) {
            const placeholder = new Option('选择一个模型…','');
            placeholder.disabled = true;
            choice.replaceChildren(placeholder,...rows.map(p=>new Option((p.name || p.model)+' · '+origin(p),p.id)));
            choiceSignature = signature;
        }
        if (!modelBusy) choice.value = selected?.id || '';
        by('home-choice').hidden = !showChoice;
        const note = selected?.share?.role==='use' ?
            '由 '+origin(selected)+' 提供，消息交给在线持钥设备推理。本机不保存密钥，操作权限由本机设置。' : '';
        setText('home-source',note);
        by('home-source').hidden = !note;
        by('home-models').hidden = !supported || (!showChoice && !note);
    }
    async function chooseModel(id) {
        if (modelBusy || !settings) return;
        if (homeBusy) { by('home-select').value = profile()?.id || ''; return; }
        const select=by('home-select'), button=by('home-discover'), before=settings;
        modelBusy = select.disabled = button.disabled = true;
        if (id) by('home-send').disabled = true;
        else button.textContent='正在查找…';
        try {
            const data = await call(id ? 'use-profile' : 'sync', id ? {id, revision:before.revision} : {});
            const next = settings===before ? data : await call('settings');
            apply(next, (next.effective || next.active)!==(before.effective || before.active));
            weviarAiSettings.receive(next);
            if (!id && !next.profiles.some(p=>p.share && p.share.role!=='owner'))
                WeviarUI.toast(data.failed ? '有设备未能同步，请检查连接后重试。' : '未发现共享模型。请在提供端给本机「只使用」权限。','warn');
        } catch (e) { WeviarUI.toast(e.message,'danger'); }
        finally {
            modelBusy = select.disabled = button.disabled = false;
            button.textContent='查找共享模型';
            by('home-send').disabled=homeBusy;
            showModels();
        }
    }

    function refresh() {
        if (!request) return;
        const agents = outside(), count = line(agents);
        if (!visible()) return;
        const online = onlineDevices().length;
        setText('home-lead', online + ' 台设备在线，' + (count ? count + ' 件事等你确认' : '没有等你处理的事'));
        showModels();
        by('home-compose').hidden = !ready();
        by('home-setup').hidden = !supported || !settings || ready();
        if (!by('home-setup').hidden) {
            const incoming = settings.profiles.some(p => p.share && p.share.role !== 'owner');
            const tip = by('home-setup').querySelector('.grow');
            const text = incoming ? '已收到共享模型，请在上方选择。无需填写密钥。' : '可以查找其他设备授权的模型，或在本机设置模型。';
            if (tip.textContent !== text) tip.textContent = text;
        }
        setText('home-profile', profile()?.name || profile()?.model || '运行设置');
        const shown = drawWeave(agents), open = [], closed = [];
        for (const row of sessions) {
            if (!shown.has('ai/' + row.id)) (ended(row.state) ? closed : open).push(row);
        }
        const visibleRows = open.concat(closed.slice(0,pastLimit));
        const more = hasOlder || closed.length > pastLimit;
        by('home-past').hidden = !visibleRows.length && !more;
        updateList('home-past-list', [visibleRows,more], () => [
            ...visibleRows.map(row => link('#/run/' + row.id, 'row', create('span', row.title, 'grow cut'), badge(...stateOf(row)))),
            more && btn('加载更多会话', async () => {
                pastLimit += 20;
                if (hasOlder && closed.length < pastLimit) { if (reading) await reading; await sync(); }
                else refresh();
            }, 'plain')
        ]);
    }

    /* 等你确认 */
    // 首页只处理一眼能看全的请求，内容较长时先打开会话看完整参数。
    function askInline({id, token, what}) {
        if (!what.inline || !what.main || what.main.length > 160 || what.main.includes('\n')) return [make('div', 'line', link('#/run/' + id, 'btn', '去处理'))];
        const run = async (op, control) => {
            for (const item of control.parentElement.children) item.disabled = true;
            try { await decide(op, id, token); }
            catch (error) { WeviarUI.toast(error.message, 'danger'); await sync(); }
        };
        const allow = btn('允许本次', () => run('approve', allow), 'ai'), deny = btn('拒绝', () => run('deny', deny));
        allow.dataset.key = 'allow/' + id;
        return [deviceTag(what.device), make('code', 'code', what.main), make('div', 'line', allow, deny)];
    }

    function waitText(condition) {
        if (condition?.kind === 'session') {
            const target = condition.target, agent = target.provider === 'claude' ? 'Claude Code' : 'Codex';
            return '正在跟踪 ' + deviceName(localId(condition.device)) + ' 上' + (target.project ? '「' + target.project + '」的 ' : '的 ') + agent + ' 会话';
        }
        if (condition?.kind === 'delay') return '等到 ' + WeviarUI.when(condition.until * 1000) + ' 再继续';
        if (condition?.kind === 'online') return '等 ' + deviceName(localId(condition.device)) + ' 上线后继续';
        if (condition?.kind === 'agent_ready') return '等 ' + deviceName(localId(condition.device)) + ' 的 ' +
            (condition.provider === 'claude' ? 'Claude Code' : 'Codex') + ' 就绪后验证会话，最晚等到 ' + WeviarUI.when(condition.until * 1000);
        return '等任务完成后继续';
    }
    function waitTitle(wait) {
        const condition = wait?.condition || {};
        if (condition.kind === 'online' || condition.kind === 'session') return waitText(condition);
        return wait.detail || waitText(condition);
    }

    // Keep draft images in this tab. The same 2 MiB delegation envelope must also
    // carry the prompt, tool schemas and any context.
    async function picture(file) {
        if (!['image/png','image/jpeg','image/webp'].includes(file.type)) throw Error('只支持 PNG、JPEG 和 WebP 图片。');
        if (file.size > 32 * 1024 * 1024) throw Error('原图超过 32 MiB，请先缩小。');
        const src = await new Promise((resolve,reject) => {
            const reader = new FileReader();
            reader.onload = () => resolve(reader.result);
            reader.onerror = () => reject(Error('读取图片失败，请重新粘贴。'));
            reader.readAsDataURL(file);
        });
        const image = new Image();
        image.src = src;
        try { await image.decode(); } catch { throw Error('无法打开这张图片，请检查格式。'); }
        const w = image.naturalWidth, h = image.naturalHeight;
        if (src.length <= 700000 && Math.max(w,h) <= 4096) return src;
        const canvas = document.createElement('canvas');
        let scale = Math.min(1, 3072 / Math.max(w,h));
        for (let i=0; i<8; i++, scale*=0.8) {
            canvas.width = Math.max(1,Math.round(w*scale));
            canvas.height = Math.max(1,Math.round(h*scale));
            canvas.getContext('2d').drawImage(image,0,0,canvas.width,canvas.height);
            const url = canvas.toDataURL('image/webp',0.89);
            if (url.startsWith('data:image/') && url.length <= 700000) return url;
        }
        throw Error('图片太大，请裁剪后再发送。');
    }

    function imageTray(input, changed, locked, removable = () => !locked()) {
        const picker = Object.assign(make('input'), {type:'file', multiple:true, accept:'image/png,image/jpeg,image/webp',hidden:true});
        const strip = make('div','ai-pictures');
        strip.hidden = true;
        const enabled = () => {
            if (locked() || input.disabled) return false;
            if (profile()?.vision) return true;
            WeviarUI.toast('请先在「设置 → 中控 AI」打开「把图片交给模型」。','warn');
            return false;
        };
        const pick = button('', () => { if (enabled()) picker.click(); }, 'tool');
        pick.append(icon('image'));
        pick.title = '添加图片，也可直接粘贴';
        pick.setAttribute('aria-label','添加图片');
        input.before(strip,picker);
        input.closest('form').querySelector('.composer-foot').prepend(pick);
        let items = [];
        function render() {
            strip.hidden = !items.length;
            strip.replaceChildren(...items.map((item,i) => {
                const drop = button('', () => { if (removable()) { items = items.filter(v=>v!==item); render(); input.focus(); } });
                drop.setAttribute('aria-label','移除第 ' + (i+1) + ' 张图片');
                drop.append(icon('x'));
                const preview = item.url ? Object.assign(make('img'),{src:item.url,alt:'待发送图片 '+(i+1)}) :
                    create('span',item.error || '处理图片中…',item.error?'sub near':'sub');
                return make('div','ai-picture',preview,drop);
            }));
            changed();
        }
        function add(files) {
            if (!files.length || !enabled()) return;
            if (items.length+files.length>2) return WeviarUI.toast('每条消息最多放两张图片。','warn');
            for (const file of files) {
                const item = {profile:profile().id, revision:revision()};
                items.push(item);
                item.ready = picture(file).then(url=>{item.url=url;},error=>{item.error=error.message;})
                    .then(()=>{if(items.includes(item)) render();});
            }
            render();
            input.focus();
        }
        picker.addEventListener('change',()=>{ add([...picker.files]); picker.value=''; });
        input.addEventListener('paste',event=>{
            const files = [...(event.clipboardData?.files || [])];
            if (!files.length) return;
            event.preventDefault();
            add(files);
        });
        return {add, get items(){return items;}, set(list=[]) { items=list; render(); },
            disable(value){pick.disabled=value;},
            async urls() {
                const batch = items;
                if (!batch.length) return undefined;
                await Promise.all(batch.map(i=>i.ready));
                if (batch!==items || batch.some(i=>i.profile!==profile()?.id || i.revision!==revision()) || !profile()?.vision)
                    throw Error('图片或模型设置已变化，请移除图片并重新添加。');
                const failed=batch.find(item=>item.error);
                if (failed) throw Error(failed.error);
                return batch.map(i=>i.url);
            }};
    }

    let homeImages, homeBusy = false;
    /* 对话 */
    const drafts = new Map();
    let talkPart;
    const talk = () => talkPart ||= (() => {
        let current = '', data = null, generation = 0, busy = false, poll = null, shown = 0, cols = [], host = '', failure = '';
        const log = make('div', 'talk-log'), waitsEl = make('div'), ask = make('div'), hint = create('p', '', 'meta talk-hint');
        const input = make('textarea'), send = button('', () => {}, 'send'), sendText = create('span', '发送', 'sr'), correct = btn('立即纠正', () => submit('correct'), 'plain'), tag = make('span', 'tag');
        const form = make('form', 'composer', input, make('div', 'composer-foot', tag, make('span', 'grow'), correct, send));
        const stop = btn('停止', () => submit('stop')), resume = btn('恢复', () => submit('resume')), status = make('span'), heading = create('h1', '', 'cut run-title');
        const usageLine = create('summary', '', 'meta'), usageDetail = create('p', '', 'sub');
        const budgetLink = () => btn('调整预算', () => {
            if (host === 'side') WeviarUI.side.close();
            move({active: SETTINGS, setting: 'ai'});
            weviarAiSettings.focusBudget();
        }, 'plain');
        const toolsDetail = create('p', '', 'sub');
        const usage = make('details', 'fold', usageLine, toolsDetail, make('div', 'line', usageDetail, budgetLink()));
        const fmt = n => Number(n).toLocaleString('zh-CN');
        const used = b => (b.estimated ? '约 ' : '') + fmt(b.tokens);
        function drawUsage(b) {
            usage.hidden = !b;
            if (!b) return;
            const {limits} = b;
            const a = data.activity;
            toolsDetail.textContent = a && '调用工具 ' + (a.tools || 0) + ' 次。';
            toolsDetail.hidden = !toolsDetail.textContent;
            usageLine.textContent = '本轮 ' + b.calls + ' / ' + limits.calls + ' 步 · ' + used(b) + ' Token';
            usageDetail.textContent = '请求 ' + b.attempts + ' / ' + limits.attempts + ' 次，含重试和摘要。累计 Token ' +
                (limits.tokens ? '上限为 ' + fmt(limits.tokens) : '不设上限') + '。' + (b.estimated ? '部分用量为估算。' : '');
        }
        const latest = btn('回到最新', () => { const box = scroller(); box.scrollTop = box.scrollHeight; }, 'latest');
        send.type = 'submit';
        send.dataset.ai = '';
        send.append(icon('up'), sendText);
        input.rows = 2;
        input.setAttribute('aria-label', '发给中控');
        hint.setAttribute('role', 'status');
        latest.hidden = true;
        form.addEventListener('submit', event => { event.preventDefault(); submit(sendOp()); });
        input.addEventListener('keydown', event => { if (WeviarUI.sends(event)) { event.preventDefault(); submit(sendOp()); } });
        const markEmpty = () => send.toggleAttribute('data-empty', !input.value.trim() && !pictures.items.length);
        const pictures = imageTray(input, markEmpty, () => busy || Boolean(data?.uncertain), () => !busy);
        input.addEventListener('input', markEmpty);
        const scroller = () => log.closest('.scroll, .body');
        const sendOp = () => data?.state === 'Paused' && data.uncertain ? (ready() ? 'resolve' : 'resolve-stop') : active(data?.state) ? 'append' : 'start';

        // 选择时冻结页面引用，不把其他设备的名称当成用户指令。
        let context = '', attachedPage = null;
        function setContext(text) {
            context = text;
            attachedPage = text ? pageContext() : null;
            tag.hidden = !text;
            if (!text) return tag.replaceChildren();
            const drop = button('', () => setContext(''));
            drop.append(icon('x'));
            drop.setAttribute('aria-label', '不附上正在看的内容');
            tag.replaceChildren('正在看 ' + text, drop);
        }

        function controls() {
            const state = data?.state || '', uncertain = state === 'Paused' && Boolean(data.uncertain), running = active(state);
            const blocked = (!ready() && !uncertain) || state === 'WaitingUser' || (state === 'Paused' && !uncertain);
            const hasWaits = Boolean(data?.waits?.length);
            input.disabled = blocked || busy;
            pictures.disable(blocked || busy || uncertain);
            send.disabled = busy || blocked;
            sendText.textContent = send.title = uncertain ? (ready() ? '提交核对结果' : '登记并停止') : running ? '追加' : '发送';
            markEmpty();
            correct.hidden = !running;
            stop.hidden = !current || uncertain || ended(state) || !state;
            resume.hidden = state !== 'Paused' || uncertain || Boolean(data?.budget?.hit || data?.budget?.malformed);
            drawUsage(data?.budget);
            correct.disabled = stop.disabled = resume.disabled = busy;
            for (const control of [...ask.querySelectorAll('button'), ...waitsEl.querySelectorAll('button')]) control.disabled = busy;
            input.placeholder = !ready() && !uncertain ? '先在设置里选择模型' : uncertain ? '写下核对的结果，例如：命令已经执行，输出正常' : state === 'WaitingUser' ? '先处理上面的请求'
                : state === 'Paused' ? '恢复后可以继续' : running ? '追加要求，会在下一步之前生效' : hasWaits ? '可以继续发话，等待中的事不受影响' : current ? '继续这件事' : '说出目标就行';
            const [label, tone] = data ? stateOf(data) : ['', 'none'];
            status.replaceChildren(label ? badge(label, tone) : '');
            const worker = data?.route?.worker;
            const ongoing = running && data?.ongoing?.length ? '正在处理 · ' + data.ongoing.map(row=>verb(row.name)).join('、') : '';
            hint.textContent = failure || (state === 'Paused' && !uncertain && !data.budget?.hit && data.error) || (state === 'Failed' && data.error)
                || ongoing || (state === 'WaitingModel' && !data.draft ? (data.activity?.tools ? '正在根据工具结果整理下一步' : '正在分析你的要求') : '') || (worker ? '由 ' + (settings?.members?.find(row => row.key === worker)?.name || '其他设备') + ' 推理' : '');
            hint.hidden = !hint.textContent;
            hint.classList.toggle('near', Boolean(failure || state === 'Failed'));
        }

        function drawAsk() {
            const b = data?.budget;
            const spent = b?.hit && data.state === 'Paused' && !data.uncertain;
            if (spent || b?.can_answer) {
                const key = [current, data.state, b.calls, b.attempts, b.tokens, b.hit, b.malformed].join('/');
                if (ask.dataset.stamp === key) return;
                ask.dataset.stamp = key;
                const card = make('section','ask');
                if (spent) {
                    const reason = {calls:'推理步数',attempts:'请求次数',tokens:'累计 Token'}[b.hit];
                    card.append(create('b', reason + '已达上限（' + (b.hit === 'tokens' ? used(b) : fmt(b[b.hit])) + ' / ' + fmt(b.limits[b.hit]) + '）'));
                }
                card.append(create('p', b.malformed ? '模型返回的工具指令未执行。可以重新整理已有结果，不会重发命令。' : spent ? '可以按当前设置追加一轮预算，或只根据已有结果回答。继续调用模型可能产生费用。' : '可以只根据已有结果回答，不再执行操作。', 'sub'),
                    make('div','line', spent && !b.malformed ? btn('追加预算并继续', () => submit('resume'), 'ai') : null,
                        b.can_answer ? btn('按已有结果回答', () => submit('answer')) : null, spent ? budgetLink() : null));
                ask.replaceChildren(card);
                return;
            }
            const item = data?.state === 'Paused' && data.uncertain ? data.uncertain : data?.approval;
            const stamp = item?.ticket ? data.state + item.ticket + (item.revision === revision()) + (item.notice || '') + (item.problem || '') : '';
            if (ask.dataset.stamp === stamp) return;
            ask.dataset.stamp = stamp;
            if (!stamp) return ask.replaceChildren();
            const card = make('section', 'ask'), act = (label, op, kind = '') => { const control = btn(label, () => submit(op, item.ticket), kind); control.dataset.op = op; return control; };
            card.dataset.ai = '';
            card.setAttribute('aria-label', '等你确认');
            const what = describe(item), uncertain = Boolean(data.uncertain), at = what.device ? deviceTag(what.device) : null;
            const more = make('details', 'sub', create('summary', '完整参数'), create('pre', '操作 ' + what.name + '\n' + what.raw, 'code'));
            more.open = !what.main;
            card.append(...[make('p', '', make('b', '', ...(uncertain ? ['不确定「' + what.label + '」有没有执行', at ? '，请到 ' : '', at, at ? ' 上核对' : ''] : ['要', at ? '在 ' : '', at, at ? ' 上' : '', what.label + '吗？']))),
                what.main ? create('code', what.main, 'code') : null, what.directory ? create('p', '目录 ' + what.directory, 'sub mono') : null,
                create('p', uncertain ? '把核对的结果写在下面。确认之前不会重新执行。' : '只允许这一次，之后同类操作仍会先问你。', 'sub'),
                uncertain ? (ready() ? act('只登记核对结果并停止', 'resolve-stop', 'plain') : null) : make('div', 'line', act('允许本次', 'approve', 'ai'), act('拒绝', 'deny')), more].filter(Boolean));
            ask.replaceChildren(card);
        }

        function drawWaits() {
            const list = data?.waits || [];
            const idle = ready() && ['Completed', 'Cancelled'].includes(data?.state);
            const key = list.map(wait => [wait.ticket, wait.revision, wait.problem || '', wait.notice || '', wait.detail || '', revision(), idle].join(':')).join('|');
            if (waitsEl.dataset.stamp === key) return;
            waitsEl.dataset.stamp = key;
            waitsEl.replaceChildren(...list.map(wait => {
                const c = wait.condition || {}, stale = Boolean(wait.problem) || wait.revision !== revision();
                const card = make('section', 'ask'), actions = make('div', 'line');
                card.dataset.ai = '';
                card.dataset.wait = wait.ticket;
                card.setAttribute('aria-label', '等待中的事');
                card.append(make('p', '', create('b', waitTitle(wait))));
                if (c.kind === 'session') {
                    const extra = {progress:'、有新进展',disconnect:'、连接中断'}[c.trigger] || '';
                    const target = c.target || {}, sid = target.session_ref?.session || target.task?.id;
                    if (sid) {
                        const path = [localId(c.device), target.session_ref ? 'claude' : 'task', sid].map(encodeURIComponent).join('/');
                        card.append(link('#/sessions/' + path, 'link', create('span','打开原会话')));
                    }
                    card.append(create('p', '结束、异常、需要输入' + extra + '时继续。', 'sub'));
                }
                card.append(create('p', c.until != null ? '最晚等到 ' + WeviarUI.when(c.until * 1000) : '不设最晚时间', 'sub'));
                if (wait.problem) card.append(create('p', wait.problem, 'sub near'));
                else if (wait.revision !== revision()) card.append(create('p', '中控的权限已经改过，不会自动继续。要接着等，请按现在的权限恢复。', 'sub near'));
                else if (wait.notice) card.append(create('p', wait.notice, 'sub near'));
                function add(label, op, style) {
                    const button = btn(label, () => submit(op, wait.ticket), style);
                    button.dataset.op = op;
                    button.dataset.ticket = wait.ticket;
                    actions.append(button);
                }
                if (stale) add('按当前权限恢复', 'rearm', 'ai');
                else if (idle) add('立即继续', 'continue');
                add('取消', 'unwait', 'plain');
                card.append(actions);
                return card;
            }));
        }

        const block = () => { const last = log.lastElementChild; return last && !last.hasAttribute('data-me') ? last : null; };
        function answer() {
            const old = block();
            if (old) return old;
            const who = make('p', 'who', icon('weave'), '中控'), node = make('div', 'said', who);
            who.dataset.ai = '';
            log.append(node);
            return node;
        }
        function toolDetails(event, label, name) {
            const view = make('details', 'ai-tool', make('summary','',...label));
            const session = current;
            const row = (section, title) => {
                const pre = make('pre','code');
                const copy = btn('复制', async () => {
                    try { await navigator.clipboard.writeText(pre.textContent); copy.textContent='已复制'; }
                    catch { WeviarUI.toast('浏览器不允许复制，请手动选择。','warn'); }
                },'plain');
                const more = btn('加载更多', loadPage, 'plain');
                let offset=0;
                async function loadPage() {
                    more.disabled = copy.disabled = true;
                    more.textContent = '读取中…';
                    try {
                        const data = await call('tool-detail',{session,seq:event.seq,section,offset,revision:revision()});
                        if (!view.isConnected || session!==current) return;
                        if (!offset) pre.textContent='';
                        pre.append(document.createTextNode(data.text));
                        offset = data.next;
                        more.hidden = offset == null;
                        more.textContent = '加载更多';
                        copy.disabled = false;
                    } catch (err) {
                        if (!offset) pre.textContent = err.message;
                        else WeviarUI.toast(err.message, 'warn');
                        more.textContent = '重试';
                    } finally { more.disabled = false; }
                }
                view.append(make('div','line',create('b',title,'grow sub'),copy),pre,more);
                loadPage();
            };
            view.addEventListener('toggle', () => {
                if (!view.open || view.dataset.loaded) return;
                view.dataset.loaded='yes';
                view.append(create('p',name,'meta mono'));
                row('arguments','调用参数');
                row('result','返回结果');
            });
            return view;
        }
        function step(event) {
            const [, name, result] = /^(.*) · (.*)$/.exec(event.text) || [, event.text, ''], owner = event.receipt?.task?.owner_device || event.device;
            const at = owner ? cols.indexOf(localId(owner)) + 1 : 0, body = answer(), good = result === '已返回' || !result;
            let list = body.lastElementChild;
            if (!list.classList.contains('steps')) {
                list = make('ol', 'steps');
                body.append(list);
            }
            const graph = make('span', 'step-graph', ...[0, ...cols.map((_, i) => i + 1)].map(k => {
                const warp = create('i', '', 'warp');
                warp.style.setProperty('--k', String(k));
                warp.style.setProperty('--c', k ? WeviarUI.color(colorKey(cols[k - 1])) : 'var(--accent)');
                return warp;
            }));
            graph.setAttribute('aria-hidden', 'true');
            const dot = create('i', '', 'dot');
            dot.style.setProperty('--k', String(at));
            dot.style.setProperty('--c', at ? WeviarUI.color(colorKey(cols[at - 1])) : 'var(--accent)');
            dot.toggleAttribute('data-open', !good);
            graph.append(dot);
            const label = at ? ['在 ', deviceTag(cols[at - 1]), ' 上' + verb(name)] : [verb(name)], task = event.receipt?.task;
            const text = make('div','');
            if (event.seq && !event.synthetic) text.append(toolDetails(event,label,name));
            else if (task?.id) text.append(make('details','',make('summary','',...label),create('pre',JSON.stringify(task,null,2),'code')));
            else text.append(...label);
            if (event.note) text.append(create('p',event.note,'sub'));
            const detail = ({capability_not_reported:'设备没有提供会话入口，无法确认会话是否还在。', device_unreachable:'目前无法确认设备连接。',
                agent_wait_timeout:'等待服务就绪超时。', session_list_read:'已读到会话目录。', no_project_selected:'没有选中项目。',
                session_read_not_granted:'未获持续读取会话的权限。', project_read_not_granted:'未获持续读取项目的权限。'})[event.finding] ||
                ({unavailable:'未找到当前可用的操作。',timeout:'读取超时，数据是否存在仍待核实。',binding_changed:'设备或账户已变更。',permission:'操作不可用或未获授权。',invalid_arguments:'操作参数有误。'})[event.error_code];
            if (detail) text.append(create('p', detail, 'sub'));
            const elapsed = event.elapsed_ms == null ? '' : event.elapsed_ms < 1000 ? event.elapsed_ms + ' ms' : (event.elapsed_ms/1000).toFixed(1) + ' 秒';
            const row = make('li', 'step', graph, text, create('span', good ? elapsed : '没有成功', good ? 'meta' : 'meta near'));
            row.style.setProperty('--n', String(cols.length + 1));
            if (event.seq) row.dataset.seq = event.seq;
            list.append(row);
        }
        function append(event) {
            if (event.kind === 'user') {
                const node = make('div', 'said', create('div', event.text, 'said-text'));
                if (event.image_count) node.append(make('div','line sub',icon('image'),event.image_count+' 张图片'));
                node.dataset.me = '';
                log.append(node);
            } else if (event.kind === 'tool') step(event);
            else if (event.kind === 'summary') answer().append(make('details','fold',create('summary','判断依据'),create('p',event.text,'said-text sub')));
            else if (event.kind === 'assistant') answer().append(renderAgentMarkdown(event.text));
            else {
                const asked = /^等待单次授权 · (.*)$/.exec(event.text), text = asked ? '问过你要不要' + verb(asked[1]) : statusNotes[event.text] ?? event.text;
                if (text) answer().append(create('p', text, 'meta said-status'));
            }
        }

        function draw(reset) {
            const box = scroller(), follow = reset || !box || box.scrollHeight - box.scrollTop - box.clientHeight < 80;
            const events = data?.events || [];
            const rebuild = reset || events.length < shown;
            const owners = new Set(rebuild ? [] : cols);
            for (let i = rebuild ? 0 : shown; i < events.length; i++) {
                const owner = events[i].receipt?.task?.owner_device;
                if (owner) owners.add(localId(owner));
            }
            const next = [...owners];
            if (reset || events.length < shown || next.join() !== cols.join()) { log.replaceChildren(); shown = 0; cols = next; }
            const working = log.querySelector('[data-ongoing]');
            const keepOpen = working?.open;
            working?.remove();
            log.querySelector('[data-draft]')?.remove();
            for (const event of events.slice(shown)) append(event);
            shown = events.length;
            if (data?.ongoing?.length) {
                const batch=make('details','fold ai-ongoing',create('summary','本批操作 · '+data.ongoing.length+' 项'));
                batch.dataset.ongoing='yes';
                batch.open=Boolean(keepOpen);
                for (const row of data.ongoing) batch.append(create('p',verb(row.name),'sub'),create('pre',row.arguments,'code'));
                answer().append(batch);
            }
            if (data?.draft) {
                const live = make('div', '', renderAgentMarkdown(data.draft));
                live.dataset.draft = 'yes';
                answer().append(live);
            }
            drawWaits();
            drawAsk();
            controls();
            retitle();
            if (follow && box) box.scrollTop = box.scrollHeight;
            mark();
        }
        function retitle() {
            const text = WeviarUI.rowsById(sessions).get(current)?.title || data?.events?.find(event => event.kind === 'user')?.text.slice(0, 50) || '中控会话';
            if (heading.textContent !== text) heading.textContent = text;
        }
        // 别的窗口或首页也能处理同一个会话，列表读到新状态时对话跟着更新。
        function waitsKey(value) {
            return (value?.waits || []).map(wait => [wait.ticket, wait.revision, wait.problem || '', wait.notice || ''].join(':')).join('|');
        }
        function observe() {
            if (!host || !current) return;
            retitle();
            const listed = WeviarUI.rowsById(sessions).get(current);
            // 旧版列表没有版本号。同一状态下票据也可能发生变化，需按原频率读取详情。
            if (!busy && data && (!listed?.version || listed.version !== data.version || listed.state !== data.state)) {
                if (!active(data.state)) read(false, true);
                return;
            }
            const next = details.get(current);
            if (!busy && next && data && !active(data.state) && next !== data && (next.state !== data.state || next.events.length !== data.events.length
                || waitsKey(next) !== waitsKey(data)
                || (next.approval || next.uncertain)?.ticket !== (data.approval || data.uncertain)?.ticket)) read();
        }
        function mark() {
            const box = scroller();
            latest.hidden = !box || box.scrollHeight - box.scrollTop - box.clientHeight < 160;
        }

        async function read(reset = false, observing = false) {
            clearTimeout(poll);
            const seq = ++generation;
            if (!current) { data = null; draw(true); return; }
            try {
                const next = await readDetail(current);
                if (seq !== generation) return;
                const changed = reset || failure || next !== data;
                failure = '';
                data = next;
                if (changed) draw(reset);
                if (!host) return;
                if (active(data.state)) poll = setTimeout(() => read(), 500);
                else if ((data.state === 'Completed' || data.state === 'Cancelled') && data.waits?.length) poll = setTimeout(() => read(), 3500);
                else if (!observing) sync();
            } catch (error) {
                if (seq !== generation) return;
                failure = error.message;
                if (reset) { data = null; draw(true); } else controls();
                if (host) poll = setTimeout(() => read(reset), 2500);
            }
        }

        async function submit(op, ticket) {
            if (busy) return;
            const resolving = op === 'resolve' || op === 'resolve-stop';
            const writes = resolving || ['start', 'append', 'correct'].includes(op), text = writes ? input.value.trim() : '';
            if (writes && !text && (resolving || !pictures.items.length)) return input.focus();
            if (resolving && pictures.items.length) return WeviarUI.toast('核对回执只收文字，请先移除图片。','warn');
            if (resolving) ticket = data.uncertain.ticket;
            const attached = context && op === 'start' && !current ? attachedPage : undefined;
            const seq = ++generation;
            clearTimeout(poll);
            busy = true;
            controls();
            try {
                const inline_images = writes && pictures.items.length ? await pictures.urls() : undefined;
                if (seq !== generation) return;
                const value = await call(op, {session: current, revision: revision(), text, page: attached, ticket, inline_images});
                if (seq !== generation) return;
                if (writes) { drafts.delete(current); input.value = ''; pictures.set(); setContext(''); }
                if (resolving || op === 'approve' || op === 'deny') delete ask.dataset.stamp;
                if (['unwait', 'continue', 'rearm'].includes(op)) delete waitsEl.dataset.stamp;
                const fresh = current !== value.id;
                current = value.id;
                inflight.delete(current);
                if (fresh && host === 'run') move({active: HOME, run: current}, true);
                failure = '';
                busy = false;
                await sync();
                await read(fresh);
            } catch (error) {
                if (seq !== generation) return;
                failure = error.message;
                if (active(data?.state)) poll = setTimeout(() => read(), 2500);
            } finally {
                busy = false;
                controls();
                if (writes && host) input.focus({preventScroll: true});
            }
        }

        function open(id) {
            if (id === current && data) return read();
            if (input.value.trim() || pictures.items.length) drafts.set(current, {text:input.value, images:pictures.items}); else drafts.delete(current);
            current = id;
            data = details.get(id) || null;
            input.value = drafts.get(id)?.text || '';
            pictures.set(drafts.get(id)?.images);
            failure = '';
            delete ask.dataset.stamp;
            delete waitsEl.dataset.stamp;
            log.replaceChildren();
            shown = 0;
            return read(true);
        }
        function detach() {
            host = '';
            clearTimeout(poll);
            generation++;
        }
        function page(id) {
            if (host !== 'run') {
                detach();
                host = 'run';
                const back = link('#/', 'btn plain icon', icon('back')), box = make('div', 'scroll', make('div', 'talk', log, waitsEl, ask));
                back.setAttribute('aria-label', '返回中控');
                box.addEventListener('scroll', mark);
                setContext('');
                by('run-view').replaceChildren(make('div', 'talk-wrap', make('header', 'talk-head head', back, make('div', 'grow', heading), status, resume, stop), box,
                    make('div', 'talk-foot', make('div', 'talk-send', latest, hint, usage, form))));
                open(id);
            } else if (id !== current) open(id);
        }
        function side(id = '') {
            WeviarUI.side.open('ai', '中控', (root, header) => {
                detach();
                host = 'side';
                header.firstChild.prepend(icon('weave'));
                header.firstChild.classList.add('side-ai');
                const full = btn('打开中控页', () => { const run = current; WeviarUI.side.close(); move({active: HOME, run}); }, 'plain');
                header.lastChild.before(status, full);
                const box = make('div', 'body', log, waitsEl, ask);
                box.addEventListener('scroll', mark);
                root.append(box, make('div', 'foot', make('div', 'talk-send', latest, hint, usage, make('div', 'line side-act', resume, stop), form)));
                setContext(id ? '' : subject());
            }, () => { if (host === 'side') detach(); });
            open(id);
        }
        return {page, side, detach, observe, get host() { return host; }, get current() { return current; }, get running() { return active(data?.state); },
            fill(text) { input.value = text; markEmpty(); input.focus(); },
            paste(files,text) { if (text) input.setRangeText(text,input.selectionStart,input.selectionEnd,'end'); pictures.add(files); },
            begin(text) { input.value = text; if (pictures.items.length) return input.focus(); return submit(sendOp()); }};
    })();

    // 中控栏在其他页面上，用一句话说明用户正在看什么。
    function pageContext() {
        const parts = trails[layout.active] || [];
        const kind = layout.active;
        if (kind === DEVICE) return {kind, device:layout.selected};
        if (kind === PROJECTS) return {kind,project_id:parts[0]};
        if (kind === AGENTS) return {kind,device:parts[0],provider:parts[1],session:parts[2]};
        return {kind,path:subject()};
    }

    function subject() {
        if (layout.active === AGENTS) {
            const [device, agent, session] = trails[AGENTS] || [];
            if (device && session) return deviceName(localId(device)) + ' 的 ' + (agent === 'claude' ? 'Claude Code' : 'Codex') + ' 会话';
        }
        if (layout.active === DEVICE && !layout.all) return deviceName(layout.selected);
        if (layout.active === STORAGE) return storageView.where?.() || '';
        if (layout.active === PROJECTS) return projectView.context?.() || '';
        return '';
    }

    async function begin(text, fromForm = false) {
        const input = by('home-goal');
        if (modelBusy || homeBusy || (!text && !(fromForm && homeImages.items.length))) return false;
        homeBusy = true;
        by('home-send').disabled = input.disabled = true;
        homeImages.disable(true);
        try {
            const inline_images = fromForm && homeImages.items.length ? await homeImages.urls() : undefined;
            const data = await call('start', {session: '', revision: revision(), text, inline_images});
            if (fromForm) { input.value = ''; homeImages.set(); }
            move({active: HOME, run: data.id});
            sync();
            return true;
        } catch (error) { WeviarUI.toast(error.message, 'danger'); return false; }
        finally { homeBusy = false; by('home-send').disabled = input.disabled = false; homeImages.disable(false); }
    }
    // 中控栏里直接交代。侧栏已经打开时接着那段对话说，否则另开一段。
    function tell(text) {
        if (layout.active === HOME) return begin(text);
        const open = talk().host === 'side';
        if (!open) talk().side('');
        return talk().begin(text);
    }
    // 只填好内容，由用户改完再发。
    function draft(text) {
        if (layout.active === HOME && !layout.run) { by('home-goal').value = text; by('home-goal').focus(); return; }
        talk().side('');
        talk().fill(text);
    }

    function show(run) {
        by('ai-fresh').hidden = !run;
        by('ai-memory').hidden = !ready();
        if (run) talk().page(run);
        else {
            if (talk().host === 'run') talk().detach();
            refresh();
            syncTasks();
        }
    }

    async function load() {
        try { settings = await call('settings'); } catch { settings = null; }
        refresh();
        return settings;
    }
    // 保存设置后调用。模型或地址变了，旧会话不能接着用。
    function apply(next, changed) {
        settings = next;
        refresh();
        if (changed && talk().host === 'side') talk().side('');
    }

    function start(api, on) {
        request = api;
        supported = on;
        WeviarUI.setAssistant({ready, tell, draft});
        const goal = by('home-goal');
        homeImages = imageTray(goal, () => {}, () => homeBusy);
        by('home-compose').addEventListener('submit', event => { event.preventDefault(); begin(goal.value.trim(),true); });
        goal.addEventListener('keydown', event => { if (WeviarUI.sends(event)) { event.preventDefault(); begin(goal.value.trim(),true); } });
        by('command-query').addEventListener('paste', event => {
            const files = [...(event.clipboardData?.files || [])];
            if (!files.length || !ready()) return;
            event.preventDefault();
            const bar = event.currentTarget, text = bar.value;
            bar.blur();
            if (layout.active === HOME && !layout.run) {
                if (text) goal.setRangeText(text,goal.selectionStart,goal.selectionEnd,'end');
                homeImages.add(files);
            } else {
                if (layout.active !== HOME && talk().host !== 'side') talk().side('');
                talk().paste(files,text);
            }
            bar.value = '';
        });
        by('home-select').addEventListener('change',event=>chooseModel(event.target.value));
        by('home-discover').addEventListener('click',()=>chooseModel(''));
        for (const id of ['home-run', 'home-configure']) by(id).addEventListener('click', () => move({active: SETTINGS, setting: 'ai'}));
        by('ai-memory').addEventListener('click', () => WeviarUI.side.key === 'memory' ? WeviarUI.side.close() : memory());
        document.addEventListener('visibilitychange', () => { if (!document.hidden) sync(); });
        line();
        if (!supported) return;
        load().then(sync).finally(() => { syncTasks(); schedule(); });
    }

    /* 记忆 */
    function memory() {
        const kinds = {preference: '偏好', fact: '事实', howto: '做法'};
        const kindLabel = kind => kinds[kind] || kinds.fact;
        const deviceText = id => {
            if (!id) return '';
            if (id === 'local' || id === selfId()) return deviceName('local');
            const known = devices.get(id) || snapshot?.directory?.find(row => row.id === id);
            return known ? known.name || id : id;
        };
        WeviarUI.side.open('memory', '中控的记忆', root => {
            const status = create('p', '', 'sub'), list = make('div'), form = make('form', 'memory-form');
            const name = make('input', 'input'), kind = make('select', 'input'), value = make('textarea', 'input'), device = make('input', 'input'), save = btn('保存', () => {}, 'primary');
            name.name = 'name'; name.required = true; name.maxLength = 50;
            kind.name = 'kind'; kind.append(new Option('事实', 'fact'), new Option('偏好', 'preference'), new Option('做法', 'howto'));
            value.name = 'value'; value.required = true; value.maxLength = 650; value.rows = 3;
            device.name = 'device'; device.maxLength = 200; device.placeholder = '做法适用的设备名或 ID，可留空'; device.autocomplete = 'off';
            save.type = 'submit';
            form.append(make('label', 'field', '名称', name), make('label', 'field', '类型', kind), make('label', 'field', '内容', value), make('label', 'field', '适用设备', device), make('div', 'line', make('span', 'grow'), save));
            root.append(make('div', 'body', status, list, make('h3', '', '新增或修改'), form));
            async function change(op, args = {}) {
                try {
                    const data = await call('memory-' + op, {revision: revision(), ...args});
                    status.textContent = data.enabled ? '中控会记住你的偏好、事实和做法。你保存或删除过的条目，它不会再改。' : '没有开启记忆，可以在设置的「中控 AI」里打开。';
                    list.replaceChildren(...(data.memories.length ? data.memories : [null]).map(item => {
                        if (!item) return create('p', '还没有记忆。', 'sub');
                        const edit = btn('修改', () => { name.value = item.name; value.value = item.value; kind.value = kinds[item.kind] ? item.kind : 'fact'; device.value = item.device || ''; value.focus(); }, 'plain');
                        const remove = btn('删除', async () => {
                            if (await WeviarUI.confirm({title: '删除记忆', description: '删除「' + item.name + '」？', impact: '中控之后不会自动重新记住它。', confirmLabel: '删除记忆'})) change('remove', {name: item.name});
                        }, 'plain');
                        const scope = item.device ? '适用设备 ' + deviceText(item.device) : (item.kind === 'howto' ? '适用设备 通用' : '');
                        const meta = [item.pinned ? '你保存的' : '中控记下的', kindLabel(item.kind), scope, WeviarUI.when(item.updated * 1000)].filter(Boolean).join('，');
                        return make('div', 'row', make('div', 'grow', item.name, create('p', item.value), create('p', meta, 'meta')), edit, remove);
                    }));
                    if (op !== 'list') form.reset();
                } catch (error) { status.textContent = error.message; }
            }
            form.addEventListener('submit', event => { event.preventDefault(); change('save', {name: name.value, value: value.value, kind: kind.value, device: device.value}); });
            change('list');
        });
    }

    return {start, show, refresh, apply, load, memory, origin, waiting, verb, get settings() { return settings; }, request: (op, args) => call(op, args), get supported() { return supported; }};
})();

/* 设置里的「中控 AI」。保存过的密钥不会回到页面。改动先留在表单里，点保存才生效。 */
const weviarAiSettings = (() => {
    const {make} = WeviarUI;
    const groups = [['device', '设备和更新', /^(device|agent\.provider)\./], ['system', '进程、环境和电源', /^system\./], ['storage', '文件和复制', /^storage\./], ['project', '项目', /^project\./],
        ['terminal', '终端和命令', /^terminal\./], ['task', '任务', /^task\./], ['codex', 'Codex', /^agent\.codex\./], ['claude', 'Claude Code', /^agent\.claude\./], ['content', '消息', /^content\./],
        ['android', '手机', /^android\./], ['event', 'GitHub 事件', /^event\./], ['panel', '本机和成员', /^panel\./], ['other', '其他', /./]];
    const flags = ['devices', 'projects', 'events', 'memory', 'vision', 'prefer_remote'];
    const modes = [['', '关闭'], ['read', '只看'], ['ask', '每次询问'], ['allow', '始终允许']];
    let root, form, config, dirty = false, ticket = 0;
    const field = name => form.elements.namedItem(name);
    const row = (title, note, ...controls) => make('div', 'row', make('div', 'grow', title, note ? create('p', note) : null), ...controls);
    const input = (name, options = {}) => Object.assign(make('input', 'input'), {name, autocomplete: 'off', spellcheck: false, ...options});
    const toggle = (name, label) => { const node = Object.assign(make('input', 'switch'), {type: 'checkbox', name}); node.setAttribute('aria-label', label); return node; };

    function build() {
        root = document.getElementById('setting-ai');
        const url = input('url', {type: 'url', required: true, maxLength: 2048, placeholder: 'https://api.example.com/v1'});
        const key = input('key', {type: 'password', autocomplete: 'new-password', maxLength: 4096}), model = input('model', {required: true, maxLength: 256, placeholder: '填写或从列表选择'});
        const profiles = Object.assign(make('select', 'input'), {name: 'profileId'}), models = Object.assign(make('select', 'input'), {name: 'models', hidden: true});
        const scope = Object.assign(make('select', 'input'), {name:'shared'});
        scope.setAttribute('aria-label','配置范围');
        scope.append(new Option('仅本机',''), new Option('织域共享','shared'));
        scope.addEventListener('change', () => sharing(selected() || {}));
        const effort = Object.assign(make('select', 'input'), {name: 'effort'});
        effort.append(new Option('模型默认', ''), ...[['minimal', '最低'], ['low', '低'], ['medium', '中'], ['high', '高'], ['xhigh', '最高']].map(([value, label]) => new Option(label, value)));
        const act = (op, label, kind = '') => { const node = btn(label, () => { if (op !== 'save') execute(op); }, kind); node.dataset.act = op; return node; };
        const reveal = btn('显示', () => show(field('key').type === 'password'), 'plain');
        reveal.dataset.act = 'reveal';
        const clear = make('label', 'sub line clear-key', Object.assign(make('input'), {type: 'checkbox', name: 'clear_key'}), '清除保存过的密钥');
        const save = act('save', '保存', 'primary'), number = (name, label, min, max) => {
            const node = input(name, {type: 'number', required: true, min: String(min), ...(max ? {max: String(max)} : {})});
            node.setAttribute('aria-label', label);
            return make('label', 'field', label, node);
        };
        save.type = 'submit';
        for (const [node, label] of [[url, 'API 地址'], [key, 'API Key'], [model, '模型 ID'], [profiles, '配置'], [models, '可用模型'], [effort, '思考强度']]) node.setAttribute('aria-label', label);
        const search = Object.assign(make('input', 'input'), {type: 'search', placeholder: '筛选操作'});
        search.setAttribute('aria-label', '筛选操作');
        search.addEventListener('input', () => filter(search.value));
        form = make('form', 'ai-form', make('h1', '', '中控 AI'), create('p', '中控把对话和获准读取的结果发送给这里设置的模型服务。获准的共享模型可直接在中控首页使用。保存只用于修改本机设置或服务配置。', 'sub'),
            make('section', 'sect', create('h2', '模型服务'),
                row('配置', '可以保存几套，切换后点保存。', profiles, act('delete', '删除配置', 'plain')),
                row('配置名称', '留空时用模型 ID。', input('label', {maxLength: 80})),
                row('API 地址', '兼容 OpenAI 的基础地址，或完整的 /chat/completions 地址。', url),
                row('API Key', '', make('div', 'ai-key', make('div', 'line', key, reveal), clear)),
                row('模型', '', make('div', 'ai-key', make('div', 'line', model, act('models', '获取模型')), models)),
                make('details', 'fold', create('summary', '思考强度和上下文'), make('div', 'ai-params', make('label', 'field', '思考强度', effort), number('window', '上下文窗口 (Token)', 4096, 2000000), number('max_tokens', '最多输出 (Token)', 1)),
                    create('p', '服务不支持调节思考强度时，保留「模型默认」。', 'meta'))),
            make('section', 'sect', create('h2', '每轮推理预算'),
                create('p', '每次提问重新计数，接近上限时会优先整理回答。只影响本机发起的任务，保存后用于下一轮或追加预算。', 'sub'),
                make('div','ai-params', number('turn_calls','推理步数',1,512), number('turn_extra','额外请求次数',0,256), number('turn_tokens','累计 Token 上限',0,1000000000)),
                create('p', '一步可以调用多个工具。额外请求用于重试、切换设备和摘要。累计用量包含每次发送的上下文与回复，填 0 仅限制次数。实际用量在请求返回后统计。', 'meta')),
            make('section', 'sect', make('div','line',create('h2','共享与保管','grow'),act('sync','刷新共享配置','plain')),
                make('div','row',make('div','grow','配置范围',make('p','ai-scope')),scope),
                make('div','ai-sharing',create('p','','sub'),make('div','ai-roles'))),
            make('section', 'sect', create('h2', '允许中控做什么'), create('p', '设备概览和会话诊断只合并已持续允许的查询。选「每次询问」时，会先把具体操作给你看。成员增减始终由你确认。', 'sub'),
                make('div', '', row('查看设备和资源', '设备名称、状态和资源数据会发送给模型。', toggle('devices', '查看设备和资源')), row('查看项目和目录', '项目名称和目录路径会发送给模型。', toggle('projects', '查看项目和目录'))),
                make('div', 'ai-groups'), make('details', 'fold', create('summary', '按单项操作设置'), make('div', 'line ai-find', search), make('div', 'ai-catalog'))),
            make('section', 'sect', create('h2', '等待、记忆和图片'),
                row('等条件满足后继续', '支持跟踪 Claude Code 会话和 Codex 任务，也可以等设备上线、Agent 就绪或到点。跟踪需要持续允许对应的项目和状态查询。等待期间不调用模型。', toggle('events', '等条件满足后继续')),
                create('p', '', 'sub ai-watch-access'),
                row('记住我的偏好', '你保存的内容可跨模型使用。中控记下的内容只在读取、操作和图片权限一致时使用。', btn('查看记忆', () => weviarHome.memory(), 'plain'), toggle('memory', '记住我的偏好')),
                row('把图片交给模型', '允许粘贴或选择图片，也包括已授权的工具图片和手机截图。每条消息最多两张，需要模型支持图片。', toggle('vision', '把图片交给模型'))),
            make('section', 'sect', create('h2', '手机'),
                create('p', '「使用中控」允许手机给中控下指令并确认操作。「直接操作设备」允许手机以本机运行账户查看会话、运行命令、管理项目和设备，也包括本机能操作的其他设备。开关立即生效。', 'sub'),
                make('div', 'ai-roles ai-phone-list'),
                Object.assign(create('p', '', 'sub ai-phone-note'), {role: 'status'})),
            make('details', 'fold sect', create('summary', '推理设备'), create('p', '可以让其他设备代为调用模型。对方会收到对话内容，用它自己的密钥，允许对方用本机的模型后，对方可以直接使用当前服务，不会收到密钥。若要为本机已有配置选择代推理设备，双方的地址、模型和思考强度须一致。', 'sub'),
                row('优先交给其他设备', '失败时回到本机。', toggle('prefer_remote', '优先交给其他设备')), make('div', 'ai-members')),
            make('div', 'ai-save', Object.assign(create('p', '', 'sub grow'), {role: 'status'}), act('probe', '测试连接'), save));
        form.noValidate = true;
        form.addEventListener('submit', event => { event.preventDefault(); execute('save'); });
        form.addEventListener('input', event => { if (event.target.name !== 'models' && event.target !== search) { dirty = true; note(); } });
        form.addEventListener('change', drawWatchAccess);
        profiles.addEventListener('change', () => { select(profiles.value); dirty = true; });
        models.addEventListener('change', () => {
            if (models.value && models.value !== model.value) {
                model.value = models.value;
                dirty = true;
                note();
            }
        });
        url.addEventListener('input', () => { models.hidden = true; });
        key.addEventListener('input', () => { field('clear_key').checked = false; models.hidden = true; });
        field('clear_key').addEventListener('change', () => { if (field('clear_key').checked) key.value = ''; models.hidden = true; });
        root.replaceChildren(form);
    }

    const find = selector => form.querySelector(selector);
    function note(message = dirty ? '有没保存的改动。' : '', tone = '') {
        const status = find('.ai-save>p');
        status.textContent = message;
        status.classList.toggle('near', tone === 'error');
    }
    function lock(value) {
        form.toggleAttribute('inert',value);
        for (const op of ['models', 'probe', 'delete', 'save','sync']) find('[data-act=' + op + ']').disabled = value;
    }
    function show(value) {
        field('key').type = value ? 'text' : 'password';
        find('[data-act=reveal]').textContent = value ? '隐藏' : '显示';
    }

    /* 权限：整组设置和单项设置改的是同一份选择。 */
    function grant(node, mode) {
        if (mode === 'read') return node.dataset.read ? 'allow' : '';
        if (mode === 'allow' && node.options.length !== 3) return 'ask';
        return mode;
    }
    function drawWatchAccess() {
        const note = find('.ai-watch-access');
        note.hidden = !field('events').checked;
        if (note.hidden) return;
        const needs = [['Claude Code', ['project.agent.sessions', 'agent.claude.state']], ['Codex', ['task.record.list', 'task.record.get']]];
        const common = [!field('devices').checked && '查看设备和资源', !field('projects').checked && '查看项目和目录'].filter(Boolean);
        note.textContent = needs.map(([name, ids]) => {
            const missing = [...common, ...ids.filter(id => find('[data-cap="' + id + '"]')?.value !== 'allow').map(weviarHome.verb)];
            return name + (missing.length ? ' 跟踪还需始终允许「' + missing.join('」「') + '」' : ' 可以跟踪');
        }).join('。') + '。';
    }
    const PHONE_ACCESS = {assistant: {field: 'allowed', name: '使用中控'}, console: {field: 'console', name: '直接操作设备'}};
    let phoneBusy = false;
    function drawPhones() {
        const list = find('.ai-phone-list'), rows = config.phone_members || [];
        if (!list) return;
        list.replaceChildren(...(rows.length ? rows.map(member => {
            const label = member.name || '未命名手机';
            const grants = Object.entries(PHONE_ACCESS).map(([access, item]) => {
                const control = make('button', 'switch');
                control.type = 'button';
                control.dataset.access = access;
                control.setAttribute('role', 'switch');
                control.setAttribute('aria-checked', String(Boolean(member[item.field])));
                control.setAttribute('aria-label', '允许「' + label + '」' + item.name);
                control.addEventListener('click', () => togglePhone(member, access, control));
                return make('label', 'line', create('span', item.name, 'sub'), control);
            });
            const states = [
                WeviarUI.state(member.online ? '在线' : '离线', member.online ? 'good' : 'none'),
                member.notify === true ? WeviarUI.state('支持通知', 'good')
                    : member.notify === false ? WeviarUI.state('手机应用需要更新', 'warn')
                        : member.online ? WeviarUI.state('状态未知', 'none') : null,
                member.notice_reason ? WeviarUI.state(member.notice_reason, 'warn') : null,
            ].filter(Boolean);
            return make('div', 'row', make('div', 'grow', WeviarUI.dev(member.device, label)), ...states, ...grants);
        }) : [create('p', '没有可授权的手机。先在「织域成员」里加入启用原生接入的手机。', 'sub')]));
    }
    async function togglePhone(member, access, control) {
        if (phoneBusy || form.hasAttribute('inert')) return;
        phoneBusy = true;
        const item = PHONE_ACCESS[access], status = find('.ai-phone-note'), allow = !member[item.field];
        control.disabled = true;
        status.classList.remove('near');
        status.textContent = (allow ? '正在允许这台手机' : '正在撤销这台手机') + item.name + '…';
        try {
            const data = await weviarHome.request('phones', {member: member.key, access, allow});
            config = {...config, ...data, phone_members: data.phone_members || [], phones: data.phones || []};
            weviarHome.apply(data, false);
            drawPhones();
            status.textContent = (allow ? '已允许这台手机' : '已撤销这台手机') + item.name + '。';
        } catch (error) {
            control.disabled = false;
            control.setAttribute('aria-checked', String(Boolean(member[item.field])));
            status.textContent = error.message;
            status.classList.add('near');
        } finally { phoneBusy = false; }
    }
    function permissionGroup(key, title, list, profile) {
        const section = make('section', '', create('h3', title)), seg = make('div', 'seg');
        const suffix = document.createTextNode('');
        const cells = list.map(op => {
            const read = op.annotations?.readOnlyHint === true, choose = make('select', 'input');
            choose.dataset.cap = op.id;
            choose.dataset.group = key;
            if (read) choose.dataset.read = 'yes';
            choose.append(new Option('关闭', ''), new Option('每次询问', 'ask'));
            if (!op.confirm) choose.append(new Option('始终允许', 'allow'));
            choose.value = profile.grants?.[op.id] || '';
            choose.setAttribute('aria-label', op.description);
            choose.addEventListener('change', draw);
            const item = row(op.description, op.id + (read ? '' : '，会做改动'), choose);
            item.dataset.search = [title, op.id, op.direct_tool, op.description].join(' ').toLowerCase();
            section.append(item);
            return choose;
        });
        const writes = cells.filter(node => !node.dataset.read).length;
        function draw() {
            const mode = modes.find(([key]) => cells.every(node => node.value === grant(node, key)))?.[0];
            for (const item of seg.children) item.setAttribute('aria-pressed', String(item.dataset.mode === mode));
            suffix.textContent = mode == null ? '，有单独设置' : '';
        }
        async function setGroup(mode) {
            if (mode === 'allow' && writes && !await WeviarUI.confirm({title: '始终允许', description: '始终允许中控使用「' + title + '」里的全部操作？', confirmLabel: '始终允许',
                impact: '包括会修改、删除、运行命令或发送内容的操作，执行前不再问你。成员增减仍会逐次确认。'})) return;
            if (!form.contains(seg)) return;
            for (const node of cells) node.value = grant(node, mode);
            dirty = true;
            note();
            draw();
            drawWatchAccess();
        }
        seg.dataset.group = key;
        seg.setAttribute('role', 'group');
        seg.setAttribute('aria-label', title);
        for (const [mode, label] of modes) {
            if (mode === 'read' && (!writes || writes === cells.length)) continue;
            const item = button(label, () => setGroup(mode));
            item.dataset.mode = mode;
            seg.append(item);
        }
        draw();
        const text = make('p', '', cells.length + ' 项操作' + (writes ? '，其中 ' + writes + ' 项会做改动' : '，都只是查看'), suffix);
        return {section, summary: make('div', 'row', make('div', 'grow', title, text), seg)};
    }
    function filter(text) {
        const query = text.trim().toLowerCase();
        for (const box of find('.ai-catalog').children) {
            for (const item of box.querySelectorAll('.row')) item.hidden = !item.dataset.search.includes(query);
            box.hidden = !box.querySelector('.row:not([hidden])');
        }
    }
    function loadAccess(profile) {
        for (const flag of flags) field(flag).checked = Boolean(profile[flag]);
        const rows = new Map(groups.map(([key]) => [key, []]));
        for (const op of config.catalog) {
            if (['device.directory.get', 'device.directory.list', 'project.workspace.list'].includes(op.id)) continue;
            const [key] = groups.find(([, , test]) => test.test(op.id));
            rows.get(key).push(op);
        }
        const used = groups.filter(([key]) => rows.get(key).length)
            .map(([key, title]) => permissionGroup(key, title, rows.get(key), profile));
        find('.ai-groups').replaceChildren(...used.map(group => group.summary));
        find('.ai-catalog').replaceChildren(...used.map(group => group.section));
        find('.ai-members').replaceChildren(...(config.members?.length ? config.members.map(member => {
            const check = (key, label) => {
                const node = Object.assign(make('input'), {type: 'checkbox', value: member.key, checked: Boolean(profile[key]?.includes(member.key))});
                node.dataset.direction = key;
                return make('label', 'sub line', node, label);
            };
            return make('div', 'row', make('div', 'grow', WeviarUI.dev(member.device, member.name), create('p', '运行账户 ' + member.account)), check('workers', '交给它推理'), check('callers', '让它用本机的模型'));
        }) : [create('p', '没有其他可以选的电脑。', 'sub')]));
        drawWatchAccess();
    }

    const accessNames = {owner: '创建者', manage: '管理配置', hold: '保管密钥', use: '只使用'};
    const selected = () => WeviarUI.rowsById(config.profiles).get(field('profileId').value);
    const sharedRoles = () => {
        const share = selected()?.share;
        if (!field('shared').value) return {};
        if (share && !['owner', 'manage'].includes(share.role)) return share.roles;
        const entries = [...form.querySelectorAll('[data-credential]')].filter(n => n.value).map(n => [n.dataset.credential, n.value]);
        if (share?.role === 'manage') entries.push([share.local, 'manage']);
        return Object.fromEntries(entries);
    };
    function sharing(profile) {
        const share = profile.share, shared = !!field('shared').value, members = config.members || [];
        const replica = share && share.role !== 'owner', editable = !replica || share.role === 'manage';
        const owner = members.find(m => m.key === share?.owner);
        field('shared').disabled = !!replica;
        for (const k of ['label','url','key','clear_key','model','effort','window','max_tokens']) field(k).disabled = !editable;
        field('key').closest('.row').hidden = !editable;
        find('[data-act=models]').hidden = !editable;
        find('[data-act=delete]').hidden = !profile.id || !!replica;
        find('.ai-members').closest('details').hidden = shared;
        find('.ai-sharing').hidden = !shared;
        const protection = {dpapi: 'Windows 账户保护', service: '系统密钥环', file: '账户私有文件加密'}[profile.protection];
        const summary = find('.ai-scope');
        summary.replaceChildren();
        if (share) {
            summary.append(replica ? (owner ? WeviarUI.dev(owner.device, owner.name) : '创建端不可用') : '本机', ' 创建 · 本机权限为' + accessNames[share.role] +
                ' · 配置版本 ' + share.version + ' · 密钥版本 ' + share.key_version);
        } else summary.append(shared ? '保存后，获准的电脑会自动收到配置。' : '密钥只由本机保管。如需共享服务，可选「织域共享」，再给其他设备「只使用」权限。');
        if (protection) summary.append(' · ' + protection);
        const rows = find('.ai-roles');
        rows.replaceChildren();
        if (!shared) return;
        for (const member of members) {
            const state = deviceState(member.device), isOwner = share?.owner === member.key;
            const role = isOwner ? 'owner' : (share?.roles[member.key] || '');
            const label = member.name || '未命名设备';
            let control;
            if (editable && !isOwner) {
                control = make('select', 'input');
                control.dataset.credential = member.key;
                control.setAttribute('aria-label', label + '的共享权限');
                for (const k of ['', 'use', 'hold', 'manage']) control.append(new Option(accessNames[k] || '禁止访问', k));
                control.value = role;
            } else {
                if (!role) continue;
                control = create('span', accessNames[role], 'sub');
            }
            const note = '运行账户 ' + member.account + (member.sharing === false ? ' · 需要更新织域' : '');
            rows.append(make('div', 'row', make('div', 'grow', WeviarUI.dev(member.device, label), create('p', note)), WeviarUI.state(state.label, state.tone), control));
        }
        if (!rows.childElementCount) rows.append(create('p', '还没有可共享的电脑。先在「织域成员」里加入设备。', 'sub'));
        const hint = find('.ai-sharing>p');
        hint.textContent = editable ? '「只使用」允许对方直接使用在线持钥设备推理，不会发送密钥。保管密钥可独立推理，管理配置还可换钥和授权其他设备。操作权限与记忆由各设备分别设置。'
            : share.role === 'use' ? '本机不保存密钥。对话会交给在线的持钥设备，全部离线时暂停推理。'
            : '本机可以独立推理。模型和密钥由管理设备维护。';
        if (share?.role === 'manage') hint.textContent += ' 修改共享设置时，创建端需要在线。';
        if (share?.role === 'use' && !members.some(m => ['owner','hold','manage'].includes(m.key === share.owner ? 'owner' : share.roles[m.key]) && deviceState(m.device).tone === 'good'))
            hint.textContent += ' 目前没有确认在线的持钥设备。';
    }
    async function confirmShare(profile) {
        const old = selected()?.share;
        if (old && !['owner','manage'].includes(old.role)) return true;
        const changes = [];
        for (const m of config.members || []) {
            const next = profile.roles[m.key] || '';
            if ((old?.roles[m.key] || '') !== next) changes.push(m.name + '（' + m.account + '）改为' + (accessNames[next] || '禁止访问'));
        }
        if (old && (profile.key || profile.clear_key)) changes.push(profile.clear_key ? '清除共享密钥' : '更新共享密钥');
        if (old && !profile.shared) changes.push('停止共享，保留本机配置');
        if (!changes.length) return true;
        return WeviarUI.confirm({title:'确认共享设置',description:changes.join('。'),confirmLabel:'保存共享设置',
            impact:'持钥设备会收到密钥。撤销会在同步后生效，已复制的密钥仍需在服务商处作废。'});
    }

    function select(id) {
        const profile = WeviarUI.rowsById(config.profiles).get(id) || {window: 32768, max_tokens: 4096};
        field('profileId').value = id;
        field('label').value = profile.name || '';
        for (const name of ['url', 'model', 'effort', 'window', 'max_tokens']) field(name).value = profile[name] ?? '';
        const budget = profile.turn_budget || {calls:64,extra:16,tokens:1000000};
        for (const k of ['calls','extra','tokens']) field('turn_' + k).value = budget[k];
        loadAccess(profile);
        field('models').hidden = true;
        field('key').value = '';
        show(false);
        field('key').placeholder = profile.has_key ? (profile.env_key ? '用本机的密钥文件，留空沿用' : '已保存，留空沿用') : '不需要密钥时留空';
        field('clear_key').checked = false;
        field('clear_key').closest('label').hidden = !profile.has_key;
        field('shared').value = profile.share ? 'shared' : '';
        sharing(profile);
        note('');
    }
    function load(data) {
        config = {...data, catalog: data.catalog || [], phone_members: data.phone_members || [], phones: data.phones || []};
        field('profileId').replaceChildren(...data.profiles.map(row => new Option(row.name + (row.share ? ' · ' + (row.share.role === 'owner' ? '本机共享' : (data.members || []).find(m=>m.key === row.share.owner)?.name || '共享') : '') + (row.id === (data.effective || data.active) ? '（使用中）' : ''), row.id)), new Option('新增配置…', ''));
        const current = data.effective || data.active;
        const incoming = !current && data.profiles.find(p => p.share && p.share.role !== 'owner');
        select(incoming ? incoming.id : current);
        if (incoming) note('可在中控首页直接选择模型，无需重新保存。');
        else if (current && !data.active) note('正在使用其他设备提供的模型。需要更改本机权限时再保存。');
        drawPhones();
        const phoneNote = find('.ai-phone-note');
        if (phoneNote) { phoneNote.textContent = ''; phoneNote.classList.remove('near'); }
        dirty = false;
        lock(false);
    }
    function values() {
        const grants = {}, chosen = key => [...form.querySelectorAll('.ai-members input:checked')].filter(node => node.dataset.direction === key).map(node => node.value);
        for (const node of form.querySelectorAll('.ai-catalog select')) if (node.value) grants[node.dataset.cap] = node.value;
        return {grants, shared: !!field('shared').value, roles: sharedRoles(), workers: chosen('workers'), callers: chosen('callers'), ...Object.fromEntries(flags.map(flag => [flag, field(flag).checked])),
            turn_budget: {calls:field('turn_calls').valueAsNumber, extra:field('turn_extra').valueAsNumber, tokens:field('turn_tokens').valueAsNumber},
            id: field('profileId').value, name: field('label').value.trim(), url: field('url').value.trim(), model: field('model').value.trim(), key: field('key').value.trim(),
            clear_key: field('clear_key').checked, effort: field('effort').value, window: field('window').valueAsNumber, max_tokens: field('max_tokens').valueAsNumber};
    }
    const binding = data => { const row = activeProfile(data); return JSON.stringify(row && [row.id, row.url, row.model, row.devices, row.projects]); };

    async function execute(op) {
        if (form.hasAttribute('inert')) return;
        const profile = values();
        if (op === 'sync') {
            if (dirty && !await WeviarUI.confirm({title:'刷新共享配置',description:'重新读取配置并放弃没保存的改动？',confirmLabel:'刷新配置'})) return;
        } else if (op === 'delete') {
            if (!await WeviarUI.confirm({title: '删除配置', description: '删除「' + (profile.name || profile.model) + '」？', impact: selected()?.share ? '其他设备同步后将停止使用。已分发的密钥仍需在服务商处作废。' : '保存的密钥会一起删除，会话记录仍然保留。', confirmLabel: '删除配置'})) return;
        } else {
            if (!field('url').reportValidity()) return;
            if (op !== 'models') {
                if (!field('window').validity.valid || !field('max_tokens').validity.valid) form.querySelector('details').open = true;
                if (!form.reportValidity()) return;
                if (op === 'save' && !await confirmShare(profile)) return;
            }
        }
        const seq = ++ticket;
        lock(true);
        note({sync:'正在检查其他设备…',models: '正在获取模型…', probe: '正在测试，可能产生少量费用…', save: '正在保存…', delete: '正在删除…'}[op]);
        try {
            const data = await weviarHome.request(op, op === 'sync' ? {} : {revision: config.revision, ...(op === 'delete' ? {id: profile.id} : {profile})});
            if (seq !== ticket) return;
            if (op === 'models') {
                field('models').replaceChildren(new Option('选择模型，共 ' + data.models.length + ' 个', ''), ...data.models.map(id => new Option(id, id)));
                field('models').hidden = false;
                if (data.models.length === 1 && !profile.model) field('model').value = data.models[0];
                field('models').value = data.models.includes(field('model').value) ? field('model').value : '';
                note('找到 ' + data.models.length + ' 个模型。');
            } else if (op === 'probe') note(data.tools ? '连接成功，可以回答，也可以调用操作。' : '能回答，但没有按要求调用操作。中控可能只能聊天。', data.tools ? '' : 'error');
            else {
                const changed = binding(data) !== binding(config);
                load(data);
                weviarHome.apply(data, changed);
                if (op === 'sync') {
                    if (profile.id && data.profiles.some(p=>p.id===profile.id)) select(profile.id);
                    note(data.failed ? data.failed + ' 台设备未能同步，保留上次配置。' : '已检查在线设备，找到 ' + data.profiles.filter(p=>p.share).length + ' 套共享配置。', data.failed ? 'error' : '');
                } else note(op === 'delete' ? '已删除配置。' : '已保存。' + (profile.shared ? '其他设备连接后会自动同步。' : '正在进行的事会按新的权限继续。'));
            }
        } catch (error) { if (seq === ticket) note(error.message, 'error'); }
        finally { if (seq === ticket) lock(false); }
    }

    function receive(next) {
        if (!form || !config || form.hasAttribute('inert') || config.revision === next.revision) return;
        if (dirty || field('key').value || form.contains(document.activeElement)) {
            note('其他设备更新了配置。已保留当前输入，请刷新后核对。', 'error');
            return;
        }
        load(next);
    }

    // 进入设置页时调用。有没保存的改动时保留表单。
    async function open() {
        if (!form) build();
        if (dirty) return;
        const seq = ++ticket;
        if (!config) { lock(true); note('正在读取…'); }
        try {
            const data = await weviarHome.request('settings');
            if (seq === ticket && !dirty) {
                const changed = binding(data) !== binding(weviarHome.settings);
                load(data);
                weviarHome.apply(data,changed);
            }
        } catch (error) { if (seq === ticket) note(error.message, 'error'); }
    }
    function focusBudget() {
        requestAnimationFrame(() => {
            if (!form) return;
            const target = field('turn_calls');
            target.closest('section').scrollIntoView({block:'center'});
            target.focus({preventScroll:true});
        });
    }
    return {open,receive,focusBudget};
})();

'use strict';

// 权限。同一个键在两个 Agent 里含义相近，名称沿用各自 CLI 的叫法，native 是提交时用的原生值。
const agentPerms = {
    ask: {claude: {name: '手动确认', hint: '改文件和运行命令前都先问你', icon: 'lock', native: 'default'}},
    edit: {claude: {name: '接受编辑', hint: '直接改文件，运行命令前先问你', icon: 'pen', native: 'acceptEdits'},
        codex: {name: '人工审批', hint: '可以改工作目录，超出范围的先问你', icon: 'pen', native: 'user'}},
    look: {claude: {name: '计划模式', hint: '先读代码、列出计划，你同意后再动手', icon: 'plan', native: 'plan'},
        codex: {name: '只读', hint: '读文件、回答问题，不改动任何东西', icon: 'eye', native: 'read_only'}},
    auto: {claude: {name: '自动审核', hint: '不逐项询问，有风险的操作先由后台审查', icon: 'spark', native: 'auto'},
        codex: {name: '自动审核', hint: '可以改工作目录，超出范围的自动审查', icon: 'spark', native: 'auto_review'}}
};
const permOption = (perm, cc) => agentPerms[perm]?.[cc ? 'claude' : 'codex'];
const permKeys = cc => cc ? ['ask', 'edit', 'look', 'auto'] : ['look', 'edit', 'auto'];
const nativePerm = (perm, cc) => permOption(perm, cc)?.native || '';
const permOf = (mode, cc) => mode && permKeys(cc).find(perm => nativePerm(perm, cc) === mode) || '';
// 现在生效的权限。Claude Code 没有报告过时为空，由那台设备的设置决定。
const permNow = p => p.perm || permOf(p.mode, p.cc) || (p.cc ? '' : 'auto');
const effortNames = {minimal: '最低', low: '低', medium: '中', high: '高', xhigh: '更高', max: '最高', ultra: '极限', persistent: '持续'};
const effortHints = {ultra: '会自动分派子任务', persistent: '适合长时间运行的任务'};
// Agent 的标志。两个图形取自 simple-icons（CC0）。
function agentMark(provider) {
    const mark = WeviarUI.icon(provider);
    mark.setAttribute('class', 'mark');
    mark.dataset.agent = provider;
    return mark;
}
const toolNames = {Read: '读取文件', Edit: '修改文件', MultiEdit: '修改文件', Write: '写入文件', NotebookEdit: '修改笔记本', Bash: '运行命令', PowerShell: '运行命令', BashOutput: '读取命令输出', KillShell: '停止命令',
    Grep: '搜索内容', Glob: '查找文件', LS: '查看文件夹', WebFetch: '读取网页', WebSearch: '搜索网页', Task: '交给子任务', Agent: '交给子任务', TodoWrite: '更新计划', AskUserQuestion: '提问', ExitPlanMode: '提交计划',
    commandExecution: '运行命令', fileChange: '修改文件', webSearch: '搜索网页', mcpToolCall: '调用工具'};
function toolName(name) {
    const outside = /^mcp__(.+?)__(.+)$/.exec(name || '');
    return toolNames[name] || (outside ? outside[1] + ' 的 ' + outside[2] : name || '操作');
}

// 选择面板、附件、审批和工作区侧栏共用当前会话。异步结果都核对发起时的会话，切换后丢弃。
function agentTools({ui, client, feed, page, current, controls, note, places, choosePlace, loadModels, modelNow, effortNow, shared, nearEnd, toEnd, markEnd, refresh, answerPrompt, submitting}) {
    const {make, icon, state: badge} = WeviarUI;
    const ref = p => ({id: p.project.id, session: p.thread.thread_id});
    const error = message => { const node = create('p', message, 'note'); node.dataset.tone = 'error'; return node; };

    /* 弹出面板。贴着打开它的按钮，Esc 或点别处关闭，焦点回到原处。 */
    const box = ui('chooser');
    let kind = '', opener = null, category = 'recent', query = '', drawn = '', oldOpen = false, composing = false;
    const triggers = {place: 'place', who: 'who', can: 'can', add: 'add', files: 'add', commands: 'add'};
    const titles = {place: '在哪做', who: '模型和思考强度', can: '权限', add: '添加', files: '引用文件', commands: '命令'};
    const touch = () => window.matchMedia('(pointer: coarse)').matches;
    function close(restore = false) {
        if (!kind) return;
        ui(triggers[kind]).setAttribute('aria-expanded', 'false');
        const typed = kind === 'files' || kind === 'commands' || kind === 'add';
        kind = drawn = '';
        composing = false;
        box.hidden = true;
        box.replaceChildren();
        if (restore) (!typed && opener?.isConnected && !opener.disabled ? opener : ui('prompt')).focus({preventScroll: true});
    }
    function show(name) {
        if (kind === name) return close(true);
        close();
        kind = name;
        opener = ui(triggers[name]);
        query = drawn = '';
        oldOpen = false;
        box.hidden = false;
        box.dataset.kind = name;
        opener.setAttribute('aria-expanded', 'true');
        box.setAttribute('aria-label', titles[name]);
        if (name === 'place') { category = 'recent'; feed.refresh(); feed.loadGroups(); }
        if (name === 'who') loadQuota(page());
        draw();
        const field = box.querySelector('input'), chosen = box.querySelector('[data-col=main] :is([aria-checked=true], [aria-selected=true]):not(:disabled)');
        chosen?.scrollIntoView({block: 'nearest'});
        (field && !touch() ? field : chosen || box.querySelector('.opt:not(:disabled)'))?.focus({preventScroll: true});
    }
    // 上面放得下就在上面，否则放在空间大的一边。引用和命令与输入框同宽。
    function fit() {
        if (!kind) return;
        const host = ui('composer').getBoundingClientRect(), wide = kind === 'files' || kind === 'commands', from = (wide ? ui('compose') : opener).getBoundingClientRect(), view = ui('main').getBoundingClientRect();
        box.style.maxHeight = '';
        const up = from.top - view.top - 14, down = Math.min(view.bottom, innerHeight) - from.bottom - 14, above = box.offsetHeight <= up || up >= down;
        box.style.maxHeight = Math.max(180, above ? up : down) + 'px';
        box.style.bottom = above ? host.bottom - from.top + 6 + 'px' : 'auto';
        box.style.top = above ? 'auto' : from.bottom - host.top + 6 + 'px';
        box.style.right = wide ? '0' : kind === 'who' ? Math.max(0, Math.min(host.right - from.right, host.width - box.offsetWidth)) + 'px' : 'auto';
        box.style.left = wide ? '0' : kind === 'who' ? 'auto' : Math.max(0, Math.min(from.left - host.left, host.width - box.offsetWidth)) + 'px';
    }
    // 每种面板各自拼内容。内容没变时不重画，正在输入和正在看的位置都不动。
    function draw() {
        if (!kind || !page() || composing) return;
        const [stamp, build] = {place: placePanel, who: whoPanel, can: canPanel, add: addPanel, files: filePanel, commands: commandPanel}[kind](page());
        if (drawn === stamp) return;
        drawn = stamp;
        const held = document.activeElement?.closest?.('#agents-chooser') ? document.activeElement : null, field = held?.matches('input') && {start: held.selectionStart}, key = held?.dataset.key;
        const tops = [...box.querySelectorAll('[data-col]')].map(col => [col.dataset.col, col.scrollTop]);
        box.replaceChildren(...build());
        for (const [col, top] of tops) { const next = box.querySelector('[data-col="' + col + '"]'); if (next) next.scrollTop = top; }
        fit();
        const input = box.querySelector('input');
        if (field && input) { input.focus({preventScroll: true}); input.setSelectionRange(field.start, field.start); }
        else if (key) box.querySelector('[data-key="' + CSS.escape(key) + '"]')?.focus({preventScroll: true});
    }
    function option(key, content, run, {role = 'option', on = false, off = false} = {}) {
        const item = button('', run, 'opt');
        item.dataset.key = key;
        item.setAttribute('role', role);
        item.setAttribute(role === 'radio' ? 'aria-checked' : role === 'option' ? 'aria-selected' : 'aria-current', String(on));
        if (role !== 'radio' && role !== 'option') item.removeAttribute('role');
        item.disabled = off;
        item.append(...[content].flat().filter(Boolean));
        return item;
    }
    const tick = () => { const node = icon('check'); node.classList.add('on'); return node; };
    const lines = (title, detail) => make('span', 'grow', title, ...(detail ? [create('br'), create('span', detail, 'meta')] : []));
    const none = text => create('p', text, 'sub pop-none');
    const column = (name, role, label, ...rows) => {
        const list = make('div', 'pop-list', ...rows.filter(Boolean));
        list.dataset.col = name;
        list.setAttribute('role', role);
        list.setAttribute('aria-label', label);
        return list;
    };
    const searchBox = (placeholder, change) => {
        const input = Object.assign(make('input'), {type: 'text', value: query, placeholder, autocomplete: 'off', spellcheck: false});
        input.setAttribute('aria-label', placeholder);
        input.addEventListener('input', event => { if (event.isComposing) return; query = input.value; change?.(); draw(); });
        input.addEventListener('compositionstart', () => { composing = true; });
        input.addEventListener('compositionend', () => { composing = false; query = input.value; change?.(); draw(); });
        return make('label', 'pop-find', icon('search'), input);
    };
    // 上下移动在同一列里走，左右换列。输入框里光标到头才换列，直接打字会回到搜索框。
    function keys(event) {
        if (event.isComposing || composing || event.keyCode === 229) return;
        const {key} = event, at = document.activeElement, field = at.matches('input') ? at : null;
        if (key === 'Escape') { event.stopPropagation(); event.preventDefault(); return close(true); }
        if (kind === 'can' && /^[1-9]$/.test(key)) { event.preventDefault(); return box.querySelectorAll('.opt')[key - 1]?.click(); }
        const rows = col => [...col.querySelectorAll('.opt:not(:disabled)')], cols = [...box.querySelectorAll('[data-col]')].filter(col => rows(col).length), main = cols.find(col => col.dataset.col === 'main');
        const col = field ? main : at.closest('[data-col]');
        const chosen = target => { const list = rows(target); return list.find(row => ['aria-checked', 'aria-selected', 'aria-current'].some(name => row.getAttribute(name) === 'true')) || list[0]; };
        let to = null;
        if (key === 'Enter' && field) { event.preventDefault(); return main && rows(main)[0]?.click(); }
        if (col && ['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(key) && !(field && key !== 'ArrowDown')) {
            const list = rows(col), now = list.indexOf(at);
            to = field ? query ? list[0] : chosen(col) : key === 'Home' ? list[0] : key === 'End' ? list.at(-1) : now === 0 && key === 'ArrowUp' && col === main ? box.querySelector('input') || list[0] : list[Math.max(0, Math.min(list.length - 1, now + (key === 'ArrowDown' ? 1 : -1)))];
        } else if (col && (key === 'ArrowRight' || key === 'ArrowLeft')) {
            if (field && (field.selectionStart !== field.selectionEnd || field.selectionStart !== (key === 'ArrowRight' ? field.value.length : 0))) return;
            const next = cols[cols.indexOf(col) + (key === 'ArrowRight' ? 1 : -1)];
            to = next && chosen(next);
        } else if (key.length === 1 && key !== ' ' && !field && !event.ctrlKey && !event.metaKey && !event.altKey) return box.querySelector('input')?.focus();
        if (!to) return;
        event.preventDefault();
        to.focus();
    }

    /* 在哪做 */
    function placePanel(p) {
        const rows = places(), text = query.trim(), low = text.toLowerCase(), absolute = /^([a-z]:[\\/]|\/|~)/i.test(text);
        const ids = deviceRows().filter(row => row.local || !isPhone(findPeer(row.id), row)).map(row => row.id);
        const here = ids.includes(category) ? category : p.target.device;
        const reason = id => { const target = agentTarget(id); return !target.local && !target.connection ? deviceState(id).label : agentProviders(target).length ? '' : '没有 Agent'; };
        const trees = p.git?.worktrees?.length > 1 && !p.binding ? p.git.worktrees : [];
        const pick = row => () => { choosePlace(row); close(true); };
        const entry = (row, title = row.name) => {
            const on = row.device === p.target.device && row.path === p.dir && (row.project_id || '') === (p.binding?.project.project_id || '');
            return option(row.key, [WeviarUI.thread(colorKey(row.device)), make('span', 'grow cut', title, create('br'), make('span', 'meta', category === 'project' && !text ? '' : deviceName(row.device) + '，', row.path)),
                on ? tick() : create('span', row.usable ? row.last ? WeviarUI.when(row.last) : '' : reason(row.device) || '现在用不了', 'meta')], pick(row), {on, off: !row.usable});
        };
        const heading = label => create('p', label, 'group');
        const stamp = JSON.stringify([kind, category, text, p.dir, p.target.device, trees, ids.map(id => [id, deviceName(id), reason(id)]), rows.map(row => [row.key, row.usable, row.last])]);
        return [stamp, () => {
            let body;
            if (text) {
                body = rows.filter(row => [row.name, row.path, row.project, deviceName(row.device)].some(value => value?.toLowerCase().includes(low))).slice(0, 60).map(row => entry(row));
                if (absolute) body.unshift(option('typed', [WeviarUI.thread(colorKey(here)), lines('在 ' + deviceName(here) + ' 上使用这个路径', text)], pick({device: here, path: text}), {off: !!reason(here)}));
                if (!body.length) body = [none('没有匹配的目录。可以直接输入完整路径。')];
            } else if (category === 'project') {
                body = feed.groups().flatMap(group => [heading(group.name), ...rows.filter(row => row.project_id && group.directories.some(dir => dir.project.project_id === row.project_id && dir.project.directory_id === row.directory_id))
                    .map(row => entry(row, deviceName(row.device)))]);
                if (!body.length) body = [none('还没有织域项目。项目用来把几台设备上的目录放在一起，在「项目」页新建。')];
            } else {
                const list = category === 'recent' ? rows.filter(row => row.last && row.usable).slice(0, 12) : rows.filter(row => row.device === category && !row.project_id);
                body = list.map(row => entry(row));
                if (category === p.target.device && trees.length) body.push(heading('这个目录的工作树'), ...trees.map(path => option('tree/' + path, [icon('branch'), lines(folderName(path), path), path === p.dir && tick()],
                    pick({device: category, path}), {on: path === p.dir})));
                if (category !== 'recent') body.push(option('browse', [icon('folder'), create('span', '浏览文件夹', 'grow')], () => browse(category), {off: !!reason(category)}));
                if (!body.length) body = [none('还没有用过的目录。从左边选一台设备，或者直接输入完整路径。')];
            }
            const nav = make('nav', '', ...[['recent', '最近用过'], ['project', '织域项目']].map(([id, label]) => option('cat/' + id, label, () => { category = id; query = ''; draw(); }, {role: 'tab', on: category === id && !text})),
                heading('设备'), ...ids.map(id => option('cat/' + id, [WeviarUI.thread(colorKey(id)), create('span', deviceName(id), 'grow cut'), reason(id) ? create('span', reason(id), 'meta') : null],
                    () => { category = id; query = ''; draw(); }, {role: 'tab', on: category === id && !text, off: !!reason(id)})));
            nav.dataset.col = 'rail';
            nav.setAttribute('aria-label', '范围');
            return [make('div', 'pop-two', nav, make('div', 'pop-col', searchBox('搜索项目或目录，也可以输入完整路径'), column('main', 'listbox', '目录', ...body),
                category === 'project' && !text ? create('footer', '选中的目录决定在哪台设备上运行。同一台设备上的其他目录一起加入，别的设备按需访问。', 'meta') : null))];
        }];
    }
    async function browse(device) {
        const p = page(), target = agentTarget(device);
        close();
        try { await projectView.agentDirectories(target, () => current(p) && !submitting(), path => { if (current(p)) choosePlace({device, path}); }); }
        catch (failure) { if (current(p)) note(failure.message, true); }
    }

    /* 模型、思考强度和额度 */
    const quotas = new Map();
    function periods(p, result) {
        if (p.cc) return Object.entries(result.usage || {}).filter(([key, row]) => key !== 'extra_usage' && typeof row?.utilization === 'number').map(([key, row]) =>
            ({name: {five_hour: '5 小时', seven_day: '7 天'}[key] || key.replaceAll('_', ' '), left: 100 - row.utilization, reset: Date.parse(row.resets_at)}));
        return (result.windows || []).map(row => ({name: row.minutes ? row.minutes % 1440 === 0 ? row.minutes / 1440 + ' 天' : row.minutes % 60 === 0 ? row.minutes / 60 + ' 小时' : row.minutes + ' 分钟' : row.slot === 'primary' ? '主额度' : '次额度',
            left: 100 - row.used_percent, reset: row.resets_at * 1000}));
    }
    const quotaKey = p => JSON.stringify([p.owner, p.target.connection, p.provider]);
    async function loadQuota(p, force = false) {
        const key = quotaKey(p), old = quotas.get(key);
        if (!p.provider || (!p.cc && !p.target.caps.includes('agent.codex.limits.v1')) || (!force && old && Date.now() - old.at < 60000)) return;
        const request = {...old, at: Date.now(), loading: true};
        quotas.set(key, request);
        let next;
        try { const result = await client.invoke(p, 'limits'); next = {rows: periods(p, result), blocked: result.allowed === false}; }
        catch (failure) { next = {rows: old?.rows || [], error: failure.message}; }
        if (quotas.get(key) !== request) return;
        quotas.set(key, {...next, at: Date.now()});
        const shown = page();
        if (shown && quotaKey(shown) === key) { draw(); work(shown); }
    }
    function quotaView(p) {
        const data = quotas.get(quotaKey(p));
        if (!p.cc && !p.target.caps.includes('agent.codex.limits.v1')) return [create('p', '更新这台设备的织域后可以看到额度。', 'meta')];
        if (!data || (data.loading && !data.rows)) return [create('p', '正在读取额度…', 'meta')];
        if (!data.rows.length) return [create('p', data.error ? '没有读到额度：' + data.error : '这个账户没有提供额度信息。', 'meta')];
        return [make('div', 'quota', ...data.rows.flatMap(row => [create('span', row.name), WeviarUI.meter(100 - row.left, 100, row.name + '额度已用'),
            create('span', '剩 ' + Math.round(row.left) + '%' + (row.reset ? '，' + WeviarUI.when(row.reset) + ' 重置' : ''))])), data.blocked ? create('p', '这个账户现在不能使用常规额度。', 'near meta') : null].filter(Boolean);
    }
    // 面板底部只写剩余比例。读不到时不占地方，原因在工作区的「用量」里。
    function quotaLine(data) {
        return data?.blocked ? [create('span', '这个账户现在不能使用常规额度', 'near')] : (data?.rows || []).slice(0, 3).map(row => {
            const node = create('span', row.name + '剩 ' + Math.round(row.left) + '%', row.left <= 10 ? 'near' : '');
            if (row.reset) node.title = WeviarUI.when(row.reset) + ' 重置';
            return node;
        });
    }
    function whoPanel(p) {
        const fresh = !p.thread && !p.task, available = agentProviders(p.target).map(([id]) => id), quota = quotas.get(quotaKey(p)), now = modelNow(p), level = effortNow(p), text = query.trim().toLowerCase();
        const hit = row => !text || [row.name, row.note, row.resolved, ...row.slugs].some(value => value?.toLowerCase().includes(text));
        // 正在用的模型不在列表里时也列出来，否则看不出现在用的是哪个。
        const rows = (now && !p.models.includes(now) ? [now, ...p.models] : p.models).filter(hit), latest = rows.filter(row => !row.old), old = rows.filter(row => row.old), unfold = oldOpen || !!text || !!now?.old;
        const stamp = JSON.stringify([kind, fresh, p.provider, p.target.device, available, rows, now?.name, level, p.effort, p.effortFixed, p.currentModel, p.loadingModels, p.modelNote, quota?.rows, quota?.blocked, text, unfold]);
        return [stamp, () => {
            const choose = row => () => {
                const kept = p.currentModel && (row.slugs.includes(p.currentModel) || row.resolved === p.currentModel || row === now && !p.model);
                Object.assign(p, kept ? {model: '', modelName: ''} : {model: row.slug, modelName: row.name});
                if (p.effort && p.effort !== 'default' && !row.levels.includes(p.effort)) p.effort = '';
                controls();
                if (!row.levels.length) return close(true);
                draw();
                (box.querySelector('[data-col=levels] [aria-checked=true]') || box.querySelector('[data-col=levels] .opt'))?.focus({preventScroll: true});
            };
            const entry = row => {
                const item = option('m/' + (row.slug || 'now'), [agentMark(p.provider), ...(row.note ? [lines(row.name, (row.preset ? '默认，' : '') + '对应 ' + row.note)] : [create('span', row.name, 'grow'), row.preset && create('span', '默认', 'meta')]), row === now && tick()], choose(row), {role: 'radio', on: row === now});
                item.title = row.resolved || row.slug;
                return item;
            };
            const fold = old.length && !text ? option('old', [icon('archive'), create('span', '旧版本', 'grow'), create('span', String(old.length), 'meta'), icon('next')], () => { oldOpen = !unfold; if (now?.old && unfold) return; draw(); }, {role: 'fold'}) : null;
            if (fold) { fold.removeAttribute('aria-current'); fold.setAttribute('aria-expanded', String(unfold)); fold.lastElementChild.classList.add('fold-mark'); }
            const empty = rows.length ? null : text ? none('没有匹配的模型。') : p.loadingModels || !p.modelNote ? none('正在读取模型…') : make('div', 'pop-none', create('p', p.modelNote, 'sub'));
            const pick = value => () => {
                // 回到默认要明确告诉执行端，否则会沿用现在的强度。
                p.effort = value ? !p.model && value === p.currentEffort ? '' : value : p.currentEffort ? 'default' : '';
                controls();
                close(true);
            };
            const levels = now ? now.levels : shared(p), effort = (value, label, hint) => {
                const on = value === level || (!value && !level), item = option('e/' + (value || 'default'), [hint ? lines(label, hint) : create('span', label, 'grow'), value && value === now?.usual ? create('span', '默认', 'meta') : null, on && tick()], pick(value), {role: 'radio', on});
                item.title = value;
                return item;
            };
            const reread = button('', () => loadModels(p, true), 'tool');
            reread.append(icon('refresh'));
            reread.title = '重新读取模型列表';
            reread.setAttribute('aria-label', '重新读取模型列表');
            reread.disabled = p.loadingModels;
            const root = make('div', 'models', make('div', 'pop-col', searchBox('搜索模型'), column('main', 'radiogroup', '模型', ...latest.map(entry), fold, ...(unfold || text ? old.map(entry) : []), empty)),
                make('div', 'pop-col levels', make('header', '', '思考强度', create('span', now?.name || '', 'cut')), column('levels', 'radiogroup', '思考强度',
                    ...(!levels.length ? [none(now ? '这个模型不分强度。' : '先选一个模型。')] : p.effortFixed && level ? [effort(level, effortNames[level] || level), make('p', 'sub pop-none', '这台设备的环境变量 CLAUDE_CODE_', make('wbr'), 'EFFORT_LEVEL 固定了强度，在这里改不了。')]
                        : [(p.cc || !now?.usual) && effort('', '默认'), ...levels.map(value => effort(value, effortNames[value] || value, effortHints[value]))]))),
                make('footer', '', ...quotaLine(quota), create('span', '', 'grow'), reread));
            box.toggleAttribute('data-rail', fresh);
            root.toggleAttribute('data-rail', fresh);
            if (fresh) {
                const nav = make('nav', '', ...[['codex', 'Codex'], ['claude', 'Claude Code']].map(([id, name]) => {
                    const off = !available.includes(id), item = option('a/' + id, [agentMark(id), create('span', name, 'sr')], () => { query = ''; choosePlace({device: p.target.device, path: p.dir, binding: p.binding, project_id: p.projectId, directory_id: p.directoryId}, p, {provider: id}); loadQuota(page()); draw(); }, {role: 'tab', on: id === p.provider, off});
                    item.title = name + (off ? '：' + deviceName(p.target.device) + ' 上没有安装，或版本太旧' : '');
                    return item;
                }));
                nav.dataset.col = 'rail';
                nav.setAttribute('aria-label', 'Agent');
                root.prepend(nav);
            }
            return [root];
        }];
    }

    /* 权限。名称沿用各自 CLI 的叫法，数字键直接选。 */
    function canPanel(p) {
        const now = permNow(p), ids = permKeys(p.cc);
        return [JSON.stringify([kind, p.provider, now]), () => [column('main', 'radiogroup', '权限', ...ids.map((id, i) => {
            const {name, hint, icon: image} = permOption(id, p.cc);
            return option('p/' + id, [icon(image), lines(name, hint), now === id ? tick() : create('kbd', String(i + 1))], () => { p.perm = id === permOf(p.mode, p.cc) ? '' : id; controls(); close(true); }, {role: 'radio', on: now === id});
        }), p.cc && !now ? create('p', '没有选择时，按这台设备上 Claude Code 的设置。', 'meta') : null)]];
    }

    /* 添加：附件、引用和命令 */
    const can = {attach: p => !ui('prompt').disabled && (p.cc ? p.enhanced : p.panel), mention: p => !ui('prompt').disabled && p.panel && !!p.dir};
    function addPanel(p) {
        return [JSON.stringify([kind, can.attach(p), can.mention(p)]), () => [column('main', 'group', '添加',
            option('add/file', [icon('clip'), create('span', p.cc ? '添加文件或图片' : '添加图片', 'grow')], () => { close(); ui('file').click(); }, {role: 'item', off: !can.attach(p)}),
            option('add/files', [icon('file'), create('span', '引用文件', 'grow'), create('kbd', '@')], () => show('files'), {role: 'item', off: !can.mention(p)}),
            option('add/commands', [icon('term'), create('span', '命令', 'grow'), create('kbd', '/')], () => show('commands'), {role: 'item'}))]];
    }

    /* 引用文件和命令 */
    let fileList = null;
    function insert(text) {
        const field = ui('prompt');
        field.setRangeText(text, field.selectionStart, field.selectionEnd, 'end');
        field.focus();
        field.dispatchEvent(new Event('input', {bubbles: true}));
    }
    const workspaceKey = p => JSON.stringify([p.owner, p.target.connection, p.dir]);
    function workspace(p, view, args = {}) {
        if (!p.dir) return Promise.reject(Error('先选择目录。'));
        if (!p.panel) return Promise.reject(Error('更新这台设备的织域后才能使用。'));
        return client.manage(p, 'agent-workspace', {workspace: p.dir, view, ...args});
    }
    function filePanel(p) {
        const text = query.trim().toLowerCase(), key = JSON.stringify([workspaceKey(p), text]);
        async function load(request, offset) {
            if (request !== fileList || request.loading) return;
            request.loading = true;
            try {
                const data = await workspace(p, 'files', {query: text, offset}).catch(error => {
                    if (!offset && error.message.includes('节点管理参数不匹配')) return workspace(p, 'files');
                    throw error;
                });
                request.files = [...(request.files || []), ...data.files.filter(name => name.toLowerCase().includes(text))];
                request.next = data.next;
                request.legacy = !data.paged && data.files.length >= 500;
            } catch (failure) { request.error = failure.message; }
            finally { request.loading = false; if (request === fileList) draw(); }
        }
        if (fileList?.key !== key || Date.now() - fileList.at > 30000) {
            const request = fileList = {key, at: Date.now()};
            if (text) setTimeout(() => load(request, 0), 150);
            else load(request, 0);
        }
        const request = fileList, {files, error: failure, next, loading, legacy} = request;
        return [JSON.stringify([kind, key, files?.length, next, loading, failure]), () => {
            const rows = (files || []).map(name => {
                const at = name.lastIndexOf('/') + 1;
                return option('f/' + name, [icon('file'), create('span', name.slice(at)), create('span', name.slice(0, at), 'grow cut meta')], () => { close(); insert('@' + JSON.stringify(name) + ' '); });
            });
            if (failure) rows.push(none(failure));
            else if (loading || !files) rows.push(none('正在读取文件…'));
            else if (next != null) rows.push(option('more', '继续加载文件', () => { load(request, next); draw(); }));
            else if (legacy) rows.push(none('旧版设备仅返回部分文件，请更新后搜索。'));
            else if (!rows.length) rows.push(none('没有匹配的文件。'));
            return [make('div', 'pop-col pop-short', searchBox('按路径搜索这个目录里的文件'), column('main', 'listbox', '文件', ...rows))];
        }];
    }
    function commandPanel(p) {
        const text = query.trim().toLowerCase().replace(/^\//, '');
        const own = [['files', '引用文件', () => show('files'), !can.mention(p)], ['diff', '查看改动', () => { close(); openWork('diff'); }], ['usage', '查看额度和上下文', () => { close(); openWork('usage'); }],
            ['new', '在同一个目录新建会话', () => { close(); visitNew(p); }]];
        const native = (p.cc ? p.commands : []).map(name => String(name).replace(/^\//, '')).filter(name => /^[\w:.-]{1,80}$/.test(name));
        const match = name => !text || name.toLowerCase().includes(text);
        return [JSON.stringify([kind, text, native, p.panel, p.dir]), () => {
            const mine = own.filter(([id, label]) => match(id) || match(label)).map(([id, label, run, off]) => option('c/' + id, [create('span', '/' + id), create('span', label, 'grow meta')], run, {off}));
            const theirs = native.filter(match).map(name => option('n/' + name, create('span', '/' + name, 'grow'), () => { close(); insert('/' + name + ' '); }));
            return [make('div', 'pop-col pop-short', searchBox('搜索命令'), column('main', 'listbox', '命令', ...mine, theirs.length ? create('p', 'Claude Code 的命令，选中后填进输入框', 'group') : null, ...theirs, !mine.length && !theirs.length ? none('没有匹配的命令。') : null))];
        }];
    }
    const visitNew = p => agentPage.start({device: p.target.device, path: p.dir, binding: p.binding, provider: p.provider, model: modelNow(p)?.slug, modelName: modelNow(p)?.name, effort: effortNow(p) || undefined, perm: permNow(p) || undefined,
        project_id: p.binding?.project.project_id || p.projectId, directory_id: p.binding?.project.directory_id || p.directoryId});

    for (const name of ['place', 'who', 'can', 'add']) ui(name).addEventListener('click', () => show(name));
    box.addEventListener('keydown', keys);
    window.addEventListener('resize', fit);
    document.addEventListener('pointerdown', event => { if (kind && !event.target.closest('#agents-chooser') && !event.target.closest('#agents-composer [aria-haspopup]')) close(); });

    // 上下文用量。只有正在运行的会话读得到，点开看工作区里的详细数字。
    function drawMeter(p) {
        const {totalTokens: used, maxTokens: max} = p.live?.context || {}, part = used > 0 && max > 0 ? Math.min(100, Math.round(used / max * 100)) : -1;
        ui('meter').hidden = part < 0;
        updateList('agents-meter', part, () => {
            const ring = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
            ring.setAttribute('class', 'ring');
            ring.setAttribute('viewBox', '0 0 20 20');
            ring.setAttribute('aria-hidden', 'true');
            ring.innerHTML = '<circle cx="10" cy="10" r="7.500"/><circle cx="10" cy="10" r="7.500" pathLength="100" stroke-dasharray="' + part + ' 100"/>';
            return [ring, create('span', part + '%', part >= 80 ? 'near' : '')];
        });
        ui('meter').title = '上下文已用 ' + part + '%，点开查看';
        ui('meter').setAttribute('aria-label', '上下文已用 ' + part + '%，查看用量');
    }
    ui('meter').addEventListener('click', () => openWork('usage'));

    /* 附件 */
    function drawFiles(p) {
        ui('files').hidden = !p.files.length;
        ui('files').replaceChildren(...p.files.map((file, i) => {
            const drop = button('', () => { if (current(p) && !submitting()) { p.files.splice(i, 1); drawFiles(p); } });
            drop.append(icon('x'));
            drop.setAttribute('aria-label', '移除 ' + file.name);
            return make('span', 'tag', create('span', file.name, 'cut'), drop);
        }));
    }
    function attach(items) {
        const p = page();
        if (!p || !items.length) return;
        if (submitting()) return WeviarUI.toast('上一条正在发送，请等回执后再添加附件。', 'warn');
        if (!can.attach(p)) return WeviarUI.toast('这个会话暂时不能添加附件。', 'warn');
        const batch = [...p.files, ...items];
        if (batch.length > 8 || batch.reduce((sum, file) => sum + file.size, 0) > 2 * 1024 * 1024)
            return note('一次最多 8 个附件，共 2 MiB。大文件先复制到那台设备，再用 @ 引用。', true);
        if (!p.cc && batch.some(file => !['image/jpeg', 'image/webp', 'image/png'].includes(file.type)))
            return note('Codex 只接受 PNG、JPEG 和 WebP 图片。其他文件用 @ 引用。', true);
        p.files = batch;
        note('');
        drawFiles(p);
    }
    ui('file').addEventListener('change', event => { attach([...event.target.files]); event.target.value = ''; });
    ui('prompt').addEventListener('paste', event => { const items = [...event.clipboardData.files]; if (items.length) { event.preventDefault(); attach(items); } });
    ui('compose').addEventListener('dragover', event => event.preventDefault());
    ui('compose').addEventListener('drop', event => { event.preventDefault(); attach([...event.dataTransfer.files]); });
    const encode = p => Promise.all(p.files.map(file => new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onerror = () => reject(Error('读不到附件 ' + file.name + '，请重新添加。'));
        reader.onload = () => resolve(p.cc ? {name: file.name, data: reader.result.split(',')[1]} : reader.result);
        reader.readAsDataURL(file);
    })));

    /* 差异 */
    function diffView(text) {
        const pre = make('div', 'diff'), rows = text.split('\n');
        pre.append(...rows.slice(0, 1500).map(line => {
            const row = create('span', line || ' ');
            if (/^[+-]/.test(line)) row.dataset.d = line[0];
            if (line.startsWith('@@')) row.className = 'meta';
            return row;
        }));
        if (rows.length > 1500) pre.append(create('span', '后面还有 ' + (rows.length - 1500) + ' 行', 'meta'));
        return pre;
    }
    const compare = (before, after) => diffView([...(before ? before.split('\n').map(line => '-' + line) : []), ...(after ? after.split('\n').map(line => '+' + line) : [])].join('\n'));

    /* 等你确认和提问 */
    function questionFields(questions, answers) {
        return questions.map((question, index) => {
            const key = question.id, options = question.options || [], free = Object.assign(make('input', 'input'), {type: question.isSecret ? 'password' : 'text', placeholder: '写下你的想法'});
            free.setAttribute('aria-label', question.question + ' · 你的回答');
            if (question.isSecret) free.autocomplete = 'off';
            const group = make('div'), many = question.multiSelect === true, chosen = new Set();
            const apply = () => { answers[key] = [...chosen].map(value => value === '\0' ? (question.isSecret ? free.value : free.value.trim()) : value).filter(Boolean).join(', '); };
            group.setAttribute('role', many ? 'group' : 'radiogroup');
            group.setAttribute('aria-label', question.question);
            free.addEventListener('input', () => { chosen.add('\0'); apply(); });
            // 最后一项是自填。没有选项的问题直接填写。
            const other = !options.length || question.isOther === true;
            free.hidden = Boolean(options.length);
            group.append(...options.map(row => [row.label, row.description, row.label]).concat(options.length && other ? [['其他', '', '\0']] : []).map(([label, detail, value]) => {
                const item = option('q' + index + '/' + value, lines(label, detail), () => {
                    if (many && chosen.has(value)) chosen.delete(value); else { if (!many) chosen.clear(); chosen.add(value); }
                    for (const node of group.children) node.setAttribute('aria-checked', String(chosen.has(node.dataset.value)));
                    free.hidden = !chosen.has('\0');
                    if (!free.hidden) free.focus();
                    apply();
                }, {role: 'radio'});
                item.dataset.value = value;
                if (many) item.setAttribute('role', 'checkbox');
                return item;
            }));
            return make('div', 'ask-question', make('p', '', create('b', question.question)), group, free);
        });
    }
    function card(p, request) {
        const optional = !p.cc && !request.approval && request.blocking === false;
        const box = make(optional ? 'details' : 'section', 'ask'), buttons = make('div', 'line'), failure = create('p', '', 'near sub');
        box.setAttribute('aria-label', optional ? '可选回答' : '等你确认');
        if (optional) {
            box.open = true;
            const summary = create('summary', '可选回答，任务仍在继续', 'sub');
            box.append(summary);
            box.addEventListener('toggle', () => {
                summary.textContent = box.open ? '可选回答，任务仍在继续' : '可选回答 · ' + request.questions[0].question;
            });
        }
        failure.hidden = true;
        const send = (label, primary, work) => {
            const control = btn(label, async () => {
                failure.hidden = true;
                box.inert = true;
                try {
                    if (!current(p) || !box.isConnected || p.syncError || p.offline || p.cancelling)
                        throw Error('正在核对会话状态，请稍后再试。');
                    await work();
                    if (current(p)) refresh(p);
                } catch (reason) {
                    box.inert = false;
                    failure.textContent = reason.message;
                    failure.hidden = false;
                    if (!box.isConnected && current(p)) note(reason.message, true);
                }
            }, primary ? 'primary' : '');
            buttons.append(control);
            return control;
        };
        if (p.cc) {
            const input = parse(request.details), asks = request.name === 'AskUserQuestion' ? input?.questions : null, answers = Object.create(null);
            const generation = p.live.generation;
            const reply = response => client.invoke(p, 'respond', {...ref(p), request_id: request.id, response, expected_generation: generation || undefined});
            if (request.truncated) {
                box.append(make('p', '', create('b', '内容太长，在这里看不全')), create('p', '请在协作台里核对完整内容后再决定。', 'sub'), buttons, failure);
                buttons.append(btn('打开协作台', () => ui('console').click()));
                send('拒绝', false, () => reply({behavior:'deny', message:'用户拒绝本次操作'}));
                return box;
            }
            if (request.name === 'AskUserQuestion') {
                if (!Array.isArray(asks) || !asks.length || asks.some(q => !q?.question || !Array.isArray(q.options ?? []))) {
                    box.append(create('p','提问内容不完整，请在协作台核对。','sub'), buttons, failure);
                    send('不回答', false, () => reply({behavior: 'deny', message: '用户没有回答'}));
                    return box;
                }
                box.append(...questionFields(asks.map(question => ({...question, id: question.question, isOther: true})), answers), buttons, failure);
                send('回答', true, () => {
                    if (asks.some(question => !answers[question.question])) throw Error('还有问题没有回答。');
                    return reply({behavior: 'allow', updatedInput: {...input, answers}});
                });
                send('不回答', false, () => reply({behavior: 'deny', message: '用户没有回答'}));
                return box;
            }
            const main = input?.command || input?.file_path || input?.url || input?.path || '';
            box.append(make('p', '', create('b', 'Claude Code 想' + toolName(request.name))), ...[main ? create('code', main, 'code') : null,
                input?.old_string || input?.new_string || input?.content ? compare(input.old_string || '', input.new_string || input.content || '') : null,
                input?.description ? create('p', input.description, 'sub') : null, input?.plan ? renderAgentMarkdown(input.plan) : null, create('p', '只允许这一次。', 'sub'), buttons, failure, details(request.name, request.details, !main)].filter(Boolean));
            send('允许本次', true, () => reply({behavior: 'allow', updatedInput: input}));
            send('拒绝', false, () => reply({behavior: 'deny', message: '用户拒绝本次操作'}));
            return box;
        }
        const reply = answers => client.manage(p, 'codex-task-respond', {id: p.task, request_id: request.id, answers}), questions = request.questions || [];
        if (request.approval) {
            const info = request.details || {}, item = info.item || {}, main = [info.command, item.command].flat().filter(Boolean).join(' '), change = item.diff || item.changes?.map(row => row.diff).filter(Boolean).join('\n');
            const [question] = questions, labels = question?.options?.map(row => row.label) || ['允许本次', '拒绝'];
            box.append(make('p', '', create('b', main ? 'Codex 想运行命令' : change ? 'Codex 想修改文件' : 'Codex 需要你批准')), ...[main ? create('code', main, 'code') : null, change ? diffView(String(change)) : null,
                info.reason ? create('p', info.reason, 'sub') : null, info.cwd ? create('p', '目录 ' + info.cwd, 'sub mono') : null, info.truncated ? create('p', '内容太长，完整内容在这个任务的事件记录里。核对后再决定。', 'sub near') : create('p', '只允许这一次。', 'sub'),
                buttons, failure, details('审批', JSON.stringify(info), !main && !change)].filter(Boolean));
            labels.forEach((label, i) => send(label, i === 0, () => reply({[question?.id || 'decision']: label})));
            return box;
        }
        const answers = Object.create(null);
        box.append(...questionFields(questions, answers), buttons, failure);
        const submit = send(request.async ? '回答并引导' : '回答', true, () => {
            if (!questions.length || questions.some(question => !answers[question.id]?.trim())) throw Error('还有问题没有回答。');
            if (request.async) return answerPrompt(p, request, questions.map(q => answers[q.id]));
            return reply(answers);
        });
        if (request.async) {
            submit.dataset.guide = '';
            const conflict = create('p', '请先处理需要确认的请求。', 'sub');
            conflict.dataset.conflict = '';
            box.append(conflict);
        } else send('跳过', false, () => reply(null));
        return box;
    }
    const parse = text => { try { return JSON.parse(text); } catch { return null; } };
    function details(name, raw, open) {
        const value = parse(raw), node = make('details', 'sub', create('summary', '完整参数'), create('pre', '操作 ' + name + '\n' + (value ? JSON.stringify(value, null, 2) : raw || ''), 'code'));
        node.open = open;
        return node;
    }
    // 提交结果未知：只查询原任务，不重新提交。
    function unsure(p) {
        const box = make('div', 'note', create('span', '不确定刚才的任务有没有提交成功。先核对结果，避免重复。', 'grow'), btn('核对结果', () => refresh(p)));
        box.dataset.tone = 'warn';
        return box;
    }

    /* 正在进行的一轮：过程、流式文字和请求 */
    // Claude sends newest first and reports milliseconds. Codex appends the
    // last updated item at the end. Only the tool itself can report progress.
    function toolState(row, active) {
        if (/error|fail|declined/i.test(row.status || '') || Number(row.exit_code)) return ['失败','error'];
        if (/cancel|interrupt|stop|kill/i.test(row.status || '')) return ['已停止','none'];
        if (/completed|success|done/i.test(row.status || '') || row.exit_code === 0) return ['已完成','good'];
        if (active && /^(running|in_?progress)$/i.test(row.status)) return ['进行中','busy'];
        return ['状态未知','none'];
    }
    function toolTime(ms) {
        if (!(ms > 0)) return '';
        if (ms < 1000) return Math.round(ms) + ' 毫秒';
        return Number((ms / 1000).toFixed(1)) + ' 秒';
    }
    const toolTitle = row => [toolName(row.name), row.detail].filter(Boolean).join(' · ');
    function toolRow(p, row) {
        const text = toolTitle(row), title = create('span', text, 'grow cut');
        title.title = text;
        const head = make('summary', 'line'), body = make('div');
        const more = make('details', '', head, body);
        const remote = p.cc && p.enhanced && row.id;
        let version = 0, loaded = false, last, stamp;
        async function load() {
            if (!more.open || loaded || !current(p)) return;
            loaded = true;
            if (!remote) {
                body.append(create('pre', row.detail || text, 'code'));
                return;
            }
            const ticket = ++version;
            if (!body.childElementCount) body.append(create('p', '正在读取…', 'meta'));
            try {
                const data = await client.invoke(p, 'tool', {...ref(p), tool: row.id});
                if (ticket !== version || !current(p)) return;
                body.replaceChildren(...[data.path || data.command ? create('code', data.path || data.command, 'code') : null,
                    data.before || data.after ? compare(data.before, data.after) : null,
                    data.output ? create('pre', data.output, 'code') : null,
                    data.truncated ? create('p', '只显示部分输出。', 'meta') : null].filter(Boolean));
                if (!body.childElementCount) body.append(create('p', last === 'busy' ? '正在等待工具返回。' : '没有更多内容。', 'meta'));
            } catch (failure) {
                if (ticket !== version) return;
                loaded = false;
                body.replaceChildren(error(failure.message));
            }
        }
        more.addEventListener('toggle', load);
        const node = make('li', '', more);
        function update(item, [label, tone]) {
            const time = toolTime(item.duration);
            if (stamp === label + time) return;
            stamp = label + time;
            const done = last === 'busy' && tone !== 'busy';
            last = tone;
            head.replaceChildren(icon('down'), title, ...(time ? [create('span', time, 'meta')] : []), badge(label,tone));
            if (done) { loaded = false; version++; load(); }
        }
        return {node, update, text};
    }
    function drawSteps(p, list, active, count, capped) {
        const steps = ui('steps');
        if (!list.length) {
            steps.replaceChildren();
            p.toolRows = null;
            return;
        }
        if (!p.toolRows) {
            p.toolRows = new Map();
            steps.replaceChildren(make('details', 'sub agent-steps', make('summary','line'), make('ol'), create('p','','meta')));
        }
        const [summary, rows, notice] = steps.firstChild.children;
        const next = new Map(), nodes = [], running = [], failures = [];
        for (const [i, row] of list.entries()) {
            const key = row.id || '#' + i;
            let view = p.toolRows.get(key);
            if (!view || view.text !== toolTitle(row)) view = toolRow(p, row);
            const state = toolState(row, active);
            if (state[1] === 'busy') running.push(row);
            if (state[1] === 'error') failures.push(row);
            view.update(row, state);
            next.set(key, view);
            nodes.push(view.node);
        }
        WeviarUI.placeChildren(rows, nodes);
        p.toolRows = next;
        const latest = running[0] || list[0], [label, tone] = toolState(latest, active);
        const phase = running.length > 1 ? running.length + ' 项进行中' : running.length ? label :
            tone === 'good' ? '最近完成' : tone === 'error' ? '最近失败' : '最近操作';
        const name = create('span', toolTitle(latest), 'grow cut');
        name.title = name.textContent;
        const total = (capped ? '至少 ' : '共 ') + count + ' 步';
        const time = toolTime(latest.duration);
        summary.replaceChildren(icon('down'), badge(phase, tone), name,
            ...(time ? [create('span', time, 'meta')] : []),
            ...(failures.length && tone !== 'error' ? [badge(failures.length + ' 项失败', 'error')] : []),
            create('span', total, 'meta'));
        notice.hidden = !capped && count <= list.length;
        notice.textContent = notice.hidden ? '' : '只显示最近 ' + list.length + ' 步。';
    }
    function render(p, value, active) {
        if (!current(p)) return;
        p.live = value;
        const end = nearEnd(), list = value.tools || [];
        const capped = value.tool_count == null && list.length >= (p.cc ? 30 : 24), count = value.tool_count ?? list.length;
        const stamp = JSON.stringify([count, capped, list, active]);
        if (stamp !== p.stepKey) {
            p.stepKey = stamp;
            drawSteps(p, p.cc ? list : list.slice().reverse(), active, count, capped);
        }
        const partial = active ? value.partial || '' : '';
        const textChanged = partial !== p.partial;
        if (textChanged) {
            p.partial = partial;
            if (!partial) {
                p.stream = null;
                ui('partial').replaceChildren();
            } else {
                if (!p.stream) {
                    const body = make('div','agent-answer');
                    p.stream = {body, parser: new StreamingMarkdown(agentMarkdown()), nodes: []};
                    ui('partial').replaceChildren(make('div', 'said', create('p', p.label, 'sr'), body));
                }
                updateStreamingBody(p.stream.body, p.stream, partial, prepareAgentBlocks);
            }
        }
        const requests = active ? value.pending || [] : [];
        p.pending = requests.filter(q => p.cc || q.approval || q.blocking !== false).length;
        const keys = requests.map(q => JSON.stringify([p.owner, p.task, p.thread?.thread_id, value.generation, q]));
        const ids = JSON.stringify([keys, value.pending_more, Boolean(p.unsure)]);
        if (ids !== p.questionKey) {
            p.questionKey = ids;
            const host = ui('questions'), cards = new Map();
            requests.forEach((row, i) => {
                const key = keys[i], node = p.cards?.get(key) || card(p, row);
                const guide = node.querySelector('[data-guide]');
                if (guide) {
                    guide.disabled = !!p.pending;
                    node.querySelector('[data-conflict]').hidden = !p.pending;
                }
                cards.set(key, node);
            });
            // Remove expired siblings first so the focused field stays attached.
            p.cards?.forEach((node, key) => { if (!cards.has(key)) node.remove(); });
            p.cards = cards;
            const nodes = [...cards.values()];
            if (value.pending_more) nodes.push(create('p', '还有 ' + value.pending_more + ' 项，处理后会继续显示。', 'sub'));
            if (p.unsure) nodes.push(unsure(p));
            WeviarUI.placeChildren(host, nodes);
        }
        const hidden = !list.length && !partial && !requests.length && !p.unsure;
        if (ui('live').hidden !== hidden) ui('live').hidden = hidden;
        const controlsKey = JSON.stringify([active, p.pending, p.queued, p.mode, p.currentModel, p.currentEffort,
            value.context?.totalTokens, value.context?.maxTokens, p.unsure, p.cancelling]);
        if (p.controlsKey !== controlsKey) {
            p.controlsKey = controlsKey;
            controls();
        }
        work(p);
        if (end) toEnd(); else markEnd(textChanged && !!partial);
    }
    function reset(p) {
        p.live = null;
        p.cards = p.toolRows = p.stepKey = p.questionKey = p.partial = p.stream = p.controlsKey = undefined;
        p.pending = 0;
        for (const name of ['steps', 'partial', 'questions']) ui(name).replaceChildren();
        ui('live').hidden = true;
        close();
        drawFiles(p);
        work(p);
    }

    /* 工作区侧栏 */
    let tab = 'diff', panel = null, extensions = null;
    const tabs = [['diff', '改动'], ['tasks', '任务'], ['usage', '用量'], ['info', '会话']];
    function openWork(next = tab) {
        tab = next;
        if (WeviarUI.side.key === 'work') return drawWork(true);
        WeviarUI.side.open('work', '工作区', host => {
            const nav = make('nav', 'tabs side-tabs', ...tabs.map(([key, label]) => { const item = button(label, () => { tab = key; drawWork(true); }); item.dataset.key = key; return item; }));
            nav.setAttribute('aria-label', '工作区');
            panel = {nav, body: make('div', 'body'), stamps: {}, diff: null};
            host.append(nav, panel.body);
        }, () => { panel = null; });
        drawWork(true);
    }
    ui('work').addEventListener('click', () => WeviarUI.side.key === 'work' ? WeviarUI.side.close() : openWork());
    // 侧栏跟着当前会话走。普通更新只改有变化的部分，展开的差异不会被收起。
    function work(p) { if (panel && current(p)) drawWork(false); }
    async function readDiff(p) {
        const key = workspaceKey(p), open = panel.diff?.key === key ? panel.diff.open : new Set();
        const request = panel.diff = {key, loading: true, open};
        // 同目录的另一个会话也可以接收这次读取。切换账户、连接或目录后立即失效。
        const valid = () => panel?.diff === request && page() && workspaceKey(page()) === key;
        try {
            const summary = await workspace(p, 'summary');
            if (!valid()) return;
            page().git = summary;
            Object.assign(request, {summary, files: summary.git ? changes(summary.entries || summary.status, '') : []});
            drawWork(false);
            if (summary.git) {
                const data = await workspace(p, 'diff');
                if (!valid()) return;
                Object.assign(request, {files: changes(summary.entries || summary.status, data.diff || ''), limited: data.limited || summary.limited});
            }
        } catch (failure) { if (valid()) request.error = failure.message; }
        finally { if (valid()) { request.loading = false; drawWork(false); controls(); } }
    }
    // 按文件拆开统一差异，没有纳入 Git 的新文件只列名字。
    function changes(status, text) {
        const files = new Map();
        if (Array.isArray(status)) {
            for (const line of status) files.set(line.slice(3), {fresh: line.startsWith('??'), plus: 0, minus: 0, text: ''});
        } else for (const line of status.split('\n').filter(Boolean)) files.set(line.slice(3).replace(/^"|"$/g, '').replace(/^.* -> /, ''), {fresh: line.startsWith('??'), plus: 0, minus: 0, text: ''});
        // core.quotePath=false still quotes control characters, quotes and backslashes.
        const unquote = path => {
            if (!path?.startsWith('"') || !path.endsWith('"')) return path;
            const escapes = {a:'\x07', b:'\b', t:'\t', n:'\n', v:'\v', f:'\f', r:'\r'};
            return path.slice(1, -1).replace(/\\([0-7]{3}|.)/g, (_, c) =>
                c.length === 3 ? String.fromCharCode(parseInt(c, 8)) : escapes[c] || c);
        };
        for (const part of text.split(/^(?=diff --git )/m)) {
            const hunk = part.search(/^@@/m), header = hunk < 0 ? part : part.slice(0, hunk);
            const path = prefix => unquote(prefix?.[1].replace(/\t$/, ''));
            const to = path(/^\+\+\+ (.*)$/m.exec(header)), from = path(/^--- (.*)$/m.exec(header));
            const name = path(/^rename to (.*)$/m.exec(header)) || path(/^copy to (.*)$/m.exec(header)) ||
                (to && to !== '/dev/null' ? to : from)?.replace(/^[ab]\//, '') ||
                /^diff --git a\/(.+) b\/\1$/m.exec(header)?.[1];
            if (!name) continue;
            const body = hunk < 0 ? [] : part.slice(hunk).split('\n'), row = files.get(name) || {};
            files.set(name, {...row, text: body.join('\n').trimEnd(), plus: body.filter(line => /^\+/.test(line)).length, minus: body.filter(line => /^-/.test(line)).length});
        }
        return [...files].map(([name, row]) => ({name, ...row}));
    }
    function diffTab(p) {
        const data = panel.diff;
        if (!p.dir) return [create('p', '选好目录后可以看到改动。', 'sub')];
        if (!data || data.key !== workspaceKey(p)) { readDiff(p); return [create('p', '正在读取改动…', 'sub')]; }
        const again = btn(data.loading ? '正在读取…' : '重新读取', () => { readDiff(p); drawWork(false); }, 'plain');
        again.disabled = data.loading;
        if (data.error) return [error(data.error), make('div', 'line', again)];
        if (!data.summary) return [create('p', '正在读取改动…', 'sub')];
        if (!data.summary.git) return [create('p', '这个目录没有 Git 记录，看不到改动。', 'sub')];
        const plus = data.files.reduce((sum, row) => sum + (row.plus || 0), 0), minus = data.files.reduce((sum, row) => sum + (row.minus || 0), 0);
        return [make('p', 'line', create('b', data.summary.branch || '没有在分支上', 'grow cut'), data.files.length ? make('span', 'sub', data.files.length + ' 个文件，', create('span', '+' + plus, 'plus'), ' ', create('span', '-' + minus, 'minus')) : create('span', '没有改动', 'sub')),
            ...data.files.flatMap(row => {
                const open = data.open.has(row.name), item = button('', () => { if (open) data.open.delete(row.name); else data.open.add(row.name); drawWork(true); }, 'opt side-opt');
                item.dataset.key = 'd/' + row.name;
                item.title = row.name;
                item.disabled = !row.text;
                item.setAttribute('aria-expanded', String(open));
                item.append(create('span', row.name, 'grow mono cut'), ...(row.fresh ? [create('span', '新文件', 'meta')] : [create('span', '+' + row.plus, 'mono plus'), create('span', '-' + row.minus, 'mono minus')]));
                return open && row.text ? [item, diffView(row.text)] : [item];
            }), create('p', '与最近一次提交比较，可能包含你自己的修改。' + (data.limited ? '改动较大，仅显示部分文件或内容。' : ''), 'meta side-note'), make('div', 'line', again)];
    }
    function taskTab(p) {
        const rows = (p.live?.tasks || []).map(row => make('div', 'row', make('div', 'grow', row.description || '后台任务'), badge({running: '处理中', completed: '已完成', failed: '失败', killed: '已停止', stopped: '已停止'}[row.status] || row.status || '未知', {running: 'busy', failed: 'error'}[row.status])));
        if (p.task && !p.cc) rows.unshift(make('div', 'row', make('div', 'grow', '这一轮的任务', create('p', p.task, 'mono')), badge(p.active ? '处理中' : '已结束', p.active ? 'busy' : 'none')));
        return rows.length ? rows : [create('p', '这个会话没有后台任务。', 'sub')];
    }
    function usageTab(p) {
        const used = p.live?.context?.totalTokens, max = p.live?.context?.maxTokens, k = value => value >= 1000 ? Math.round(value / 1000) + 'k' : String(value);
        loadQuota(p);
        return [create('h3', '上下文'), ...(used == null ? [create('p', '这个会话还没有上报上下文用量。', 'sub')] : [max ? WeviarUI.meter(used, max, '上下文已用') : null, create('p', '已用约 ' + k(used) + (max ? '，共 ' + k(max) : ''), 'sub')].filter(Boolean)),
            create('h3', p.label + ' 的剩余额度', 'side-h'), ...quotaView(p)];
    }
    function infoTab(p) {
        const others = (p.binding?.directories || []).filter(dir => !(dir.deviceId === p.target.device && dir.project.working_directory === p.dir));
        const facts = [['设备', deviceTag(p.target.device)], ['Agent', p.label], ['运行账户', p.account], ['目录', p.dir && create('span', p.dir, 'mono')], ['项目', p.binding?.name],
            ['其他目录', others.length && make('span', '', ...others.flatMap((dir, i) => [i ? create('br') : '', deviceTag(dir.deviceId), create('span', ' ' + (!dir.target ? '现在用不了' : dir.deviceId === p.target.device ? '已加入' : '按需访问'), 'meta')]))]].filter(([, value]) => value);
        const diagnosis = [['会话 ID', p.thread?.thread_id], ['任务编号', p.task], ['模型', p.live?.model || p.currentModel], ['权限', p.mode], ['启动方式', p.cc && p.thread ? p.thread.managed ? '由织域启动' : '在织域以外启动' : '']].filter(([, value]) => value);
        const list = rows => make('dl', 'facts', ...rows.flatMap(([label, value]) => [create('dt', label), make('dd', typeof value === 'string' && label !== 'Agent' && rows === diagnosis ? 'mono' : '', value)]));
        const fold = make('details', 'fold', create('summary', '诊断信息'), list(diagnosis), btn('复制诊断信息', () => copyValue([['设备', deviceName(p.target.device)], ['Agent', p.label], ['目录', p.dir], ...diagnosis].map(row => row.join('：')).join('\n'))));
        fold.open = Boolean(panel.body.querySelector('details.fold')?.open);
        return [list(facts), ...(p.cc && p.thread?.managed ? connections(p) : []), fold];
    }
    // 连接的工具只在进程运行时查得到，打开这个页签才读取。
    function connections(p) {
        const key = JSON.stringify([p.owner, p.target.connection, p.project?.id, p.thread.thread_id]);
        if (extensions?.key !== key || (!extensions.loading && Date.now() - extensions.at > 30000)) {
            const request = extensions = {key, at: Date.now(), loading: true, rows: extensions?.key === key ? extensions.rows : null};
            client.invoke(p, 'extensions', ref(p)).then(data => { request.rows = data.servers; request.error = ''; }, failure => { request.error = failure.message; })
                .finally(() => { request.loading = false; request.at = Date.now(); work(p); });
        }
        const names = {connected: '已连接', failed: '连接失败', 'needs-auth': '需要登录', pending: '正在连接', disabled: '已停用'};
        return [create('h3', '连接的工具', 'side-h'), ...(extensions.rows?.length ? extensions.rows.map(row => {
            const again = row.status === 'failed' ? btn('重新连接', async () => {
                again.disabled = true;
                try { await client.invoke(p, 'mcp_reconnect', {...ref(p), server: row.name}); extensions = null; work(p); } catch (failure) { note(failure.message, true); }
            }) : null;
            return make('div', 'row', create('span', row.name, 'grow mono cut'), create('span', names[row.status] || row.status, 'sub'), again);
        }) : [create('p', extensions.loading ? '正在读取…' : extensions.error || '没有连接其他工具。', 'sub')])];
    }
    function drawWork(force) {
        const p = page();
        if (!panel || !p) return;
        for (const item of panel.nav.children) setCurrent(item, item.dataset.key === tab);
        const stamp = JSON.stringify({diff: [panel.diff?.loading, panel.diff?.error, panel.diff?.files?.length, panel.diff?.limited, p.dir, p.target.device], tasks: [p.live?.tasks, p.task, p.active],
            usage: [p.live?.context, quotas.get(quotaKey(p))], info: [p.thread, p.task, p.dir, p.mode, p.live?.model, extensions?.rows, extensions?.loading, extensions?.error, extensions?.key]}[tab]);
        if (!force && panel.stamps[tab] === stamp && panel.tab === tab && panel.page === p) return;
        const key = document.activeElement?.closest?.('#side') && document.activeElement.dataset.key, top = panel.page === p && panel.tab === tab ? panel.body.scrollTop : 0;
        const body = {diff: diffTab, tasks: taskTab, usage: usageTab, info: infoTab}[tab](p);
        panel.stamps[tab] = stamp;
        panel.tab = tab;
        panel.page = p;
        panel.body.replaceChildren(...body.filter(Boolean));
        panel.body.scrollTop = top;
        if (key) document.querySelector('#side [data-key="' + CSS.escape(key) + '"]')?.focus({preventScroll: true});
    }

    return {reset, render, encode, files: drawFiles, work, close: () => close(), show, meter: drawMeter, can, choices: p => { if (current(p)) draw(); }};
}

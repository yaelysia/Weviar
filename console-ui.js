'use strict';

// 纯格式函数。页面和 Node 测试用同一份，不碰 DOM。
const WeviarFormat = (() => {
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];
    const pad = value => String(value).padStart(2, '0');
    const clock = date => pad(date.getHours()) + ':' + pad(date.getMinutes());
    const midnight = date => new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
    function parse(value) {
        const date = value instanceof Date ? value : new Date(value ?? NaN);
        return Number.isFinite(date.getTime()) ? date : null;
    }
    function size(value) {
        if (!Number.isFinite(value) || value < 0) return '未知';
        let unit = 0;
        while (value >= 1000 && unit < units.length - 1) { value /= 1024; unit++; }
        const digits = value >= 100 || unit === 0 ? 0 : value < 1 ? 2 : 1;
        return Number(value.toFixed(digits)) + ' ' + units[unit];
    }
    // 过去的时间写相对说法，将来的时间写具体时刻。
    function when(value, now = Date.now()) {
        const date = parse(value);
        if (!date) return '';
        const today = midnight(new Date(now)), days = Math.round((midnight(date) - today) / 86400000), age = now - date.getTime();
        if (age >= 0 && age < 60000) return '刚刚';
        if (age >= 0 && age < 3600000) return Math.floor(age / 60000) + ' 分钟前';
        if (days === 0) return clock(date);
        if (days === -1) return '昨天 ' + clock(date);
        if (days === 1) return '明天 ' + clock(date);
        const short = (date.getMonth() + 1) + '月' + date.getDate() + '日';
        return date.getFullYear() === new Date(now).getFullYear() ? short + (days > 0 ? ' ' + clock(date) : '') : date.getFullYear() + '年' + short;
    }
    // 文件列表和悬停提示用完整时间，方便逐行比较。
    function stamp(value) {
        const date = parse(value);
        return date ? date.getFullYear() + '/' + pad(date.getMonth() + 1) + '/' + pad(date.getDate()) + ' ' + clock(date) : '';
    }
    // 中文后面接数字或英文时加空格，接中文时不加。
    const glue = (text, value) => text + (/^[\x21-\x7e]/.test(value) ? ' ' : '') + value;
    const updated = (value, now) => { const text = when(value, now); return !text ? '' : text === '刚刚' ? '刚刚更新' : glue('更新于', text); };
    return {size, when, stamp, glue, updated,
        rate: value => Number.isFinite(value) ? size(value) + '/s' : '',
        percent: value => Number.isFinite(value) && value >= 0 && value <= 100 ? Math.round(value) + '%' : '未知'};
})();
// 页面与回归用例共用这些构造函数，文本不经过 HTML 解析。
function consoleElements(doc) {
    function create(tag, text, cls) {
        const node = doc.createElement(tag);
        if (text) node.textContent = text;
        if (cls) node.className = cls;
        if (tag === 'button') node.type = 'button';
        return node;
    }
    function make(tag, cls, ...children) {
        const node = create(tag, '', cls);
        if (children.length) node.append(...children.filter(child => child != null && child !== false));
        return node;
    }
    function button(label, callback, cls) {
        const node = create('button', label, cls);
        node.addEventListener('click', callback);
        return node;
    }
    const btn = (label, callback, kind = '') => button(label, callback, ('btn ' + kind).trim());
    const link = (href, cls, ...children) => Object.assign(make('a', cls, ...children), {href});
    // 只移动次序变化的元素，保留展开项、焦点和已有事件绑定。
    function placeChildren(host, nodes) {
        let i = 0;
        for (const node of nodes) {
            const slot = host.children[i++];
            if (node !== slot) host.insertBefore(node, slot || null);
        }
        while (host.children.length > i) host.lastElementChild.remove();
    }
    return {create, make, button, btn, link, placeChildren};
}

// 推送和目录读取总是替换整组记录。索引跟随数组释放，重复键仍取 find 原来会命中的第一项。
function indexBy(key) {
    const indexes = new WeakMap(), empty = new Map();
    return rows => {
        if (!rows) return empty;
        let index = indexes.get(rows);
        if (!index) {
            index = new Map();
            for (const row of rows) if (!index.has(row[key])) index.set(row[key], row);
            indexes.set(rows, index);
        }
        return index;
    };
}
const WeviarIndex = {byEndpoint: indexBy('endpoint'), rowsById: indexBy('id')};

// 本机偏好允许存储不可用。发送收据另走严格读写，防止重复发送。
const WeviarPrefs = {
    load(key) { try { return JSON.parse(localStorage.getItem(key)); } catch { return null; } },
    save(key, value) { try { localStorage.setItem(key, JSON.stringify(value)); } catch { /* 空间不足或禁用存储。 */ } }
};

if (typeof module === 'object' && module.exports) module.exports = {...WeviarFormat, consoleElements, ...WeviarIndex, prefs: WeviarPrefs};

if (typeof document !== 'undefined') (() => {
    const root = document.documentElement;
    const themeKey = 'weviar.console.theme', threadKey = 'weviar.console.threads', enterKey = 'weviar.agent.enter';
    const themes = {dark: '深色', light: '浅色', system: '跟随系统'};
    const preference = window.matchMedia('(prefers-color-scheme: dark)');
    const byId = id => document.getElementById(id);
    const read = key => { try { return localStorage.getItem(key); } catch { return null; } };
    const write = (key, value) => { try { localStorage.setItem(key, value); } catch { /* 隐私模式下可能不可用。 */ } };

    function applyTheme(requested) {
        const mode = Object.hasOwn(themes, requested ?? '') ? requested : 'dark';
        root.dataset.theme = mode === 'system' ? (preference.matches ? 'dark' : 'light') : mode;
        root.dataset.mode = mode;
        for (const control of document.querySelectorAll('#theme-mode-seg [data-mode]'))
            control.setAttribute('aria-pressed', String(control.dataset.mode === mode));
    }
    function setTheme(mode) { applyTheme(mode); write(themeKey, mode); }
    applyTheme(read(themeKey));
    preference.addEventListener('change', () => { if (root.dataset.mode === 'system') applyTheme('system'); });
    window.addEventListener('storage', event => { if (event.key === themeKey || event.key === null) applyTheme(event.newValue); });

    /* 部件 */
    const elements = consoleElements(document), {make} = elements;
    function icon(name) {
        const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
        const use = document.createElementNS(svg.namespaceURI, 'use');
        svg.setAttribute('class', 'i');
        svg.setAttribute('aria-hidden', 'true');
        use.setAttribute('href', '#i-' + name);
        svg.append(use);
        return svg;
    }
    function state(label, tone = 'none') {
        const node = make('span', 'state', label);
        node.dataset.tone = tone;
        return node;
    }
    function meter(used, total, label = '占用') {
        const node = make('span', 'meter', make('i')), known = Number.isFinite(used) && Number.isFinite(total) && total > 0 && used >= 0;
        const part = known ? Math.min(1, used / total) : 0;
        node.style.setProperty('--p', part.toFixed(4));
        node.toggleAttribute('data-near', part >= .9);
        node.setAttribute('role', 'img');
        node.setAttribute('aria-label', label + (known ? ' ' + Math.round(part * 100) + '%' : '未知'));
        return node;
    }

    // 归属色按设备 ID 的顺序取没用过的颜色，记在本机。成员增减不改已有分配。
    const COLORS = 8, threads = new Map();
    try { for (const [id, color] of WeviarPrefs.load(threadKey) || []) if (typeof id === 'string' && color >= 1 && color <= COLORS) threads.set(id, color); } catch { /* 损坏的记录重新分配。 */ }
    function registerDevices(ids) {
        const fresh = [...new Set(ids)].filter(id => id && !threads.has(id)).sort();
        if (!fresh.length) return;
        const used = Array(COLORS + 1).fill(0);
        for (const color of threads.values()) used[color]++;
        for (const id of fresh) {
            let best = 1;
            for (let color = 2; color <= COLORS; color++) if (used[color] < used[best]) best = color;
            threads.set(id, best);
            used[best]++;
        }
        WeviarPrefs.save(threadKey, [...threads]);
    }
    const color = id => threads.has(id) ? 'var(--thread-' + threads.get(id) + ')' : 'var(--line-strong)';
    function thread(id) {
        const node = make('i', 'thread');
        node.style.setProperty('--c', color(id));
        return node;
    }
    const dev = (id, name) => make('span', 'dev', thread(id), name);

    /* 短提示和确认框 */
    const toastTimers = new Map(), openDialogs = [];
    let feedbackObserver;
    function placeFeedback(records = feedbackObserver?.takeRecords() || []) {
        for (const {target} of records) {
            if (target.tagName !== 'DIALOG') continue;
            const index = openDialogs.indexOf(target);
            if (index !== -1) openDialogs.splice(index, 1);
            if (target.open) openDialogs.push(target);
        }
        for (let i = openDialogs.length - 1; i >= 0; i--)
            if (!openDialogs[i].open || !openDialogs[i].isConnected) openDialogs.splice(i, 1);
        // 模态框外的提示会被遮住，也读不到，所以放进最上层的对话框里。
        const region = byId('operation-message'), host = openDialogs.at(-1) || document.body;
        if (region && region.parentNode !== host) host.append(region);
    }
    function removeToast(item) {
        clearTimeout(toastTimers.get(item)?.timer);
        toastTimers.delete(item);
        item.remove();
    }
    function syncToastTimers() {
        const now = performance.now();
        for (const [item, entry] of toastTimers) {
            if (!item.isConnected) { removeToast(item); continue; }
            if (document.hidden && entry.timer !== null) {
                clearTimeout(entry.timer);
                entry.remaining = Math.max(0, entry.remaining - (now - entry.started));
                entry.timer = null;
            } else if (!document.hidden && entry.timer === null) {
                entry.started = now;
                entry.timer = setTimeout(() => removeToast(item), entry.remaining);
            }
        }
    }
    document.addEventListener('visibilitychange', syncToastTimers);
    function toast(message, tone = 'good') {
        if (!message) return;
        placeFeedback();
        const stack = byId('toast-stack'), item = make('div', 'toast-item', message);
        item.dataset.tone = tone;
        while (stack.childElementCount >= 3) removeToast(stack.firstElementChild);
        stack.append(item);
        toastTimers.set(item, {remaining: tone === 'danger' ? 8000 : 4500, started: 0, timer: null});
        syncToastTimers();
    }
    // 每次打开只结算一次。上次关闭排队的 close 事件不能取消新一轮选择。
    function choose(dialog, readValue) {
        return new Promise(resolve => {
            const listeners = new AbortController();
            function finish(action) {
                listeners.abort();
                resolve(readValue(action));
            }
            const on = (type, callback) => dialog.addEventListener(type, callback, {signal: listeners.signal});
            function submit(event) {
                event.preventDefault();
                finish(event.type === 'submit' ? event.submitter?.value : null);
                dialog.close();
            }
            on('submit', submit);
            on('cancel', submit);
            on('beforetoggle', event => { if (event.newState === 'closed') finish(null); });
            on('close', () => { if (!dialog.open) finish(null); });
            dialog.showModal();
        });
    }
    // soft 用于能恢复的操作，确认按钮不标红。
    function confirm({title, description, impact, confirmLabel = '继续', soft = false}) {
        const dialog = byId('confirm-dialog');
        if (dialog.open) return Promise.resolve(false);
        byId('confirm-title').textContent = title;
        byId('confirm-description').textContent = description || '';
        byId('confirm-description').hidden = !description;
        byId('confirm-impact').textContent = impact || '';
        byId('confirm-impact').hidden = !impact;
        byId('confirm-accept').textContent = confirmLabel;
        byId('confirm-accept').className = 'btn ' + (soft ? 'primary' : 'danger');
        dialog.returnValue = 'cancel';
        return choose(dialog, action => {
            if (action === 'confirm') dialog.returnValue = 'confirm';
            return action === 'confirm';
        });
    }

    // 单行输入框，用于改名和新建。取消时返回 null。
    function ask({title, label, value = '', note = '', confirmLabel = '保存', placeholder = ''}) {
        const dialog = byId('ask-dialog'), input = byId('ask-value');
        if (dialog.open) return Promise.resolve(null);
        byId('ask-title').textContent = title;
        byId('ask-label').textContent = label;
        byId('ask-note').textContent = note;
        byId('ask-note').hidden = !note;
        byId('ask-accept').textContent = confirmLabel;
        input.value = value;
        input.placeholder = placeholder;
        input.required = true;
        dialog.returnValue = 'cancel';
        const answer = choose(dialog, action => action === 'confirm' ? input.value.trim() || null : null);
        input.select();
        return answer;
    }

    /* 右侧栏：中控、后台活动和会话工作区共用，同一时间只开一个。 */
    let leaveSide = null;
    const side = {
        key: null,
        // build 拿到容器和标题行。left 在关闭或换成别的内容时调用一次。
        open(key, title, build, left = null) {
            const host = byId('side');
            leaveSide?.();
            leaveSide = left;
            side.key = key;
            const heading = make('h2', 'grow', title), close = make('button', 'btn plain icon', icon('x'));
            close.id = 'side-close';
            close.setAttribute('aria-label', '关闭' + title);
            close.addEventListener('click', side.close);
            const header = make('header', '', heading, close);
            host.replaceChildren(header);
            host.setAttribute('aria-label', title);
            host.hidden = false;
            build(host, header);
            side.mark();
        },
        close() {
            const key = side.key;
            if (!key) return;
            side.key = null;
            byId('side').hidden = true;
            leaveSide?.();
            leaveSide = null;
            byId('side').replaceChildren();
            side.mark();
            document.querySelector('[data-side="' + key + '"]')?.focus({preventScroll: true});
        },
        mark() {
            for (const control of document.querySelectorAll('[data-side]')) control.setAttribute('aria-expanded', String(control.dataset.side === side.key));
        }
    };

    /* 中控栏 */
    // tell 直接交给中控，draft 只填进输入框，由用户改完再发。
    let commandProvider = () => [], assistant = {ready: () => false, tell() {}, draft() {}};
    function hand(goal, label = '交给中控') {
        if (!assistant.ready()) return null;
        const node = make('button', 'btn hand', icon('weave'), label);
        node.addEventListener('click', () => assistant.draft(goal));
        return node;
    }
    // 默认 Enter 发送，可以在「外观与输入」改成 Ctrl + Enter。组词时不发送。
    const enterSends = () => read(enterKey) !== 'ctrl';
    function sends(event) {
        if (event.key !== 'Enter' || event.isComposing || event.keyCode === 229 || event.repeat) return false;
        return event.ctrlKey || event.metaKey || (enterSends() && !event.shiftKey);
    }
    window.WeviarUI = {...WeviarFormat, ...elements, ...WeviarIndex, prefs: WeviarPrefs, choose, icon, state, meter, thread, dev, color, registerDevices, toast, confirm, ask, hand, side, sends, enterSends, setTheme, themes,
        setEnter(value) { write(enterKey, value); },
        setCommands(provider) { commandProvider = provider; },
        assistantReady: () => assistant.ready(),
        draft: text => assistant.draft(text),
        setAssistant(value) { assistant = value; }};

    document.addEventListener('DOMContentLoaded', () => {
        openDialogs.push(...document.querySelectorAll('dialog[open]'));
        feedbackObserver = new MutationObserver(placeFeedback);
        feedbackObserver.observe(document.body, {attributes: true, subtree: true, attributeFilter: ['open']});
        placeFeedback();
        applyTheme(root.dataset.mode);
        byId('theme-mode-seg').addEventListener('click', event => {
            const control = event.target.closest('button[data-mode]');
            if (control) setTheme(control.dataset.mode);
        });
        const enterSeg = byId('enter-mode-seg');
        const markEnter = () => { for (const control of enterSeg.children) control.setAttribute('aria-pressed', String((control.dataset.enter === 'enter') === enterSends())); };
        enterSeg.addEventListener('click', event => {
            const control = event.target.closest('button[data-enter]');
            if (control) { write(enterKey, control.dataset.enter); markEnter(); }
        });
        markEnter();

        const bar = byId('bar'), input = byId('command-query'), list = byId('command-list');
        let commands = [], matches = [], active = 0;
        function highlight(next) {
            active = next;
            for (const [i, row] of [...list.children].entries()) row.setAttribute('aria-selected', String(i === next));
            if (matches[next]) {
                input.setAttribute('aria-activedescendant', list.children[next].id);
                list.children[next].scrollIntoView({block: 'nearest'});
            } else input.removeAttribute('aria-activedescendant');
        }
        function close() {
            list.hidden = true;
            input.setAttribute('aria-expanded', 'false');
            bar.removeAttribute('data-open');
        }
        function execute(index) {
            const command = matches[index];
            if (!command) return;
            input.value = '';
            close();
            input.blur();
            const result = command.run();
            if (command.ai) Promise.resolve(result).then(sent => {
                if (sent === false && !input.value) input.value = command.text;
            });
        }
        function filter() {
            const text = input.value.trim(), query = text.toLocaleLowerCase();
            matches = commands.filter(({label, hint}) => (label + ' ' + hint).toLocaleLowerCase().includes(query)).slice(0, query ? 7 : 8);
            // 与某一项开头一致时先选那一项，否则先选「交给中控」。
            if (query && assistant.ready()) {
                const ask = {label: '交给中控：' + text, hint: 'Enter', ai: true, text, run: () => assistant.tell(text)};
                if (matches[0]?.label.toLocaleLowerCase().startsWith(query)) matches.push(ask); else matches.unshift(ask);
            }
            list.replaceChildren(...matches.map(({label, hint, ai}, i) => {
                const item = make('button', '', icon(ai ? 'weave' : 'search'), make('span', 'grow cut', label), make('span', 'meta cut', hint));
                item.tabIndex = -1;
                item.id = 'quick-command-' + i;
                item.title = label;
                item.setAttribute('role', 'option');
                item.toggleAttribute('data-ai', !!ai);
                item.addEventListener('mousedown', event => event.preventDefault());
                item.addEventListener('click', () => execute(i));
                return item;
            }));
            if (!matches.length) list.append(make('p', 'sub', '没有匹配的内容'));
            list.hidden = false;
            input.setAttribute('aria-expanded', 'true');
            highlight(0);
        }
        function openCommands() {
            if (bar.hidden || document.querySelector('dialog[open]')) return;
            bar.setAttribute('data-open', '');
            input.focus();
            input.select();
        }
        input.addEventListener('focus', () => {
            commands = [...commandProvider(), ...Object.entries(themes).map(([mode, label]) => ({label: label + '主题', hint: '外观', run: () => setTheme(mode)}))];
            filter();
        });
        input.addEventListener('blur', () => setTimeout(() => { if (document.activeElement !== input) close(); }, 100));
        input.addEventListener('input', filter);
        input.addEventListener('keydown', event => {
            if (event.isComposing) return;
            if (event.key === 'Escape') { event.stopPropagation(); close(); input.blur(); return; }
            if (!matches.length) return;
            if (event.key === 'Enter') execute(active);
            else if (event.key === 'ArrowDown') highlight((active + 1) % matches.length);
            else if (event.key === 'ArrowUp') highlight((active + matches.length - 1) % matches.length);
            else return;
            event.preventDefault();
        });
        byId('btn-open-cmd').addEventListener('click', openCommands);
        document.addEventListener('keydown', event => {
            if (event.defaultPrevented || event.isComposing || event.altKey) return;
            const key = String(event.key || '').toLowerCase();
            const typing = event.target.closest?.('input,textarea,select,[contenteditable]:not([contenteditable=false])');
            if (((event.ctrlKey || event.metaKey) && key === 'k') || (key === '/' && !event.ctrlKey && !event.metaKey && !typing)) {
                if (document.querySelector('dialog[open]')) return;
                event.preventDefault();
                openCommands();
            } else if (key === 'escape' && side.key && !document.querySelector('dialog[open]')) side.close();
        });
        // 「更多」菜单：点别处或选中一项后收起。
        document.addEventListener('click', event => {
            for (const menu of document.querySelectorAll('details.more[open]'))
                if (!menu.contains(event.target) || event.target.closest('.menu')) menu.open = false;
        });
    });
})();

'use strict';

(() => {
    const root = document.documentElement;
    const storageKey = 'weviar.console.theme';
    const labels = {system: '跟随系统', light: '浅色', dark: '深色'};
    const preference = window.matchMedia('(prefers-color-scheme: dark)');
    const byId = id => document.getElementById(id);

    function applyTheme(requested) {
        const mode = Object.hasOwn(labels, requested) ? requested : 'system';
        const theme = mode === 'system' ? (preference.matches ? 'dark' : 'light') : mode;
        root.dataset.theme = theme;
        root.dataset.mode = mode;
        for (const control of document.querySelectorAll('#theme-mode-seg [data-mode]')) {
            control.setAttribute('aria-pressed', String(control.dataset.mode === mode));
        }
        const indicator = byId('footer-theme');
        if (indicator) indicator.textContent = '织蓝 Cobalt · ' + (mode === 'system' ? labels[mode] + '（' + labels[theme] + '）' : labels[theme]);
    }
    function setTheme(mode) {
        applyTheme(mode);
        try { localStorage.setItem(storageKey, mode); } catch { /* Private storage can be unavailable. */ }
    }
    let initial;
    try { initial = localStorage.getItem(storageKey); } catch {}
    applyTheme(initial);
    preference.addEventListener('change', () => {
        if (root.dataset.mode === 'system') applyTheme('system');
    });
    window.addEventListener('storage', event => {
        if (event.key === storageKey || event.key === null) applyTheme(event.newValue);
    });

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
        const region = byId('operation-message'), host = openDialogs.at(-1) || document.body;
        // A live region outside a modal is inert and painted below its backdrop.
        // Keep the existing region inside the top modal, including nested dialogs.
        if (region && region.parentNode !== host) host.append(region);
    }
    function removeToast(item) {
        clearTimeout(toastTimers.get(item)?.timer);
        toastTimers.delete(item);
        item.remove();
    }
    function syncToastTimers() {
        const now = performance.now();
        for (const [item, state] of toastTimers) {
            if (!item.isConnected) { removeToast(item); continue; }
            if (document.hidden && state.timer !== null) {
                clearTimeout(state.timer);
                state.remaining = Math.max(0, state.remaining - (now - state.started));
                state.timer = null;
            } else if (!document.hidden && state.timer === null) {
                state.started = now;
                state.timer = setTimeout(() => removeToast(item), state.remaining);
            }
        }
    }
    document.addEventListener('visibilitychange', syncToastTimers);

    function toast(message, tone = 'good') {
        if (!message) return;
        placeFeedback();
        const stack = byId('toast-stack');
        const item = document.createElement('div');
        item.className = 'toast-item';
        item.dataset.tone = tone;
        item.textContent = message;
        while (stack.childElementCount >= 4) removeToast(stack.firstElementChild);
        stack.append(item);
        toastTimers.set(item, {remaining:tone === 'danger' ? 8000 : 4500, started:0, timer:null});
        syncToastTimers();
    }

    function confirm({title, description, impact, confirmLabel = '确认'}) {
        const dialog = byId('confirm-dialog');
        if (dialog.open) return Promise.resolve(false);
        byId('confirm-title').textContent = title;
        byId('confirm-description').textContent = description || '';
        byId('confirm-impact').textContent = impact || '';
        byId('confirm-impact').hidden = !impact;
        byId('confirm-accept').textContent = confirmLabel;
        dialog.returnValue = 'cancel';
        return new Promise(resolve => {
            const listeners = new AbortController();
            function settle(accepted) {
                listeners.abort();
                if (dialog.open) dialog.close(accepted ? 'confirm' : 'cancel');
                resolve(accepted);
            }
            dialog.addEventListener('submit', event => {
                event.preventDefault();
                settle(event.submitter?.value === 'confirm');
            }, {signal: listeners.signal});
            dialog.addEventListener('cancel', event => {
                event.preventDefault();
                settle(false);
            }, {signal: listeners.signal});
            dialog.addEventListener('close', () => {
                if (!dialog.open) settle(false);
            }, {signal: listeners.signal});
            dialog.showModal();
        });
    }

    let commandProvider = () => [];
    window.WeviarUI = {toast, confirm, setCommands(provider) { commandProvider = provider; }};

    document.addEventListener('DOMContentLoaded', () => {
        openDialogs.push(...document.querySelectorAll('dialog[open]'));
        feedbackObserver = new MutationObserver(placeFeedback);
        feedbackObserver.observe(document.body, {attributes:true, subtree:true, attributeFilter:['open']});
        placeFeedback();
        applyTheme(root.dataset.mode);
        byId('theme-mode-seg').addEventListener('click', event => {
            const control = event.target.closest('button[data-mode]');
            if (control) setTheme(control.dataset.mode);
        });

        const dialog = byId('command-dialog');
        const input = byId('command-query');
        const list = byId('command-list');
        let commands = [], matches = [], activeIndex = 0;

        function highlight(next) {
            activeIndex = next;
            for (const [i, row] of Array.from(list.children).entries()) {
                row.setAttribute('aria-selected', String(i === next));
            }
            if (matches[next]) {
                const row = list.children[next];
                input.setAttribute('aria-activedescendant', row.id);
                row.scrollIntoView({block: 'nearest'});
            } else input.removeAttribute('aria-activedescendant');
        }
        function execute(index) {
            const command = matches[index];
            if (!command) return;
            dialog.close();
            command.run();
        }
        function filter() {
            const query = input.value.trim().toLocaleLowerCase();
            matches = commands.filter(({label, hint}) => (label + ' ' + hint).toLocaleLowerCase().includes(query));
            list.replaceChildren(...matches.map(({label, hint}, i) => {
                const item = document.createElement('button');
                item.type = 'button';
                item.tabIndex = -1;
                item.id = 'quick-command-' + i;
                item.setAttribute('role', 'option');
                const name = document.createElement('span');
                name.className = 'command-label';
                name.textContent = label;
                item.title = label;
                const detail = document.createElement('small');
                detail.textContent = hint;
                detail.title = hint;
                item.append(name, detail);
                item.addEventListener('click', () => execute(i));
                return item;
            }));
            if (!matches.length) {
                const empty = document.createElement('p');
                empty.textContent = '没有匹配的命令';
                list.append(empty);
            }
            highlight(0);
        }
        function openCommands() {
            if (byId('btn-open-cmd').hidden || document.querySelector('dialog[open]')) return;
            commands = [...commandProvider(), ...Object.entries(labels).map(([mode, label]) => ({
                label, hint: '主题', run: () => setTheme(mode)
            }))];
            input.value = '';
            dialog.showModal();
            filter();
            input.focus();
        }
        byId('btn-open-cmd').addEventListener('click', openCommands);
        input.addEventListener('input', filter);
        input.addEventListener('keydown', event => {
            if (event.isComposing || !matches.length) return;
            if (event.key === 'Enter') execute(activeIndex);
            else if (event.key === 'ArrowDown') highlight((activeIndex + 1) % matches.length);
            else if (event.key === 'ArrowUp') highlight((activeIndex + matches.length - 1) % matches.length);
            else return;
            event.preventDefault();
        });
        document.addEventListener('keydown', event => {
            if (event.defaultPrevented || event.isComposing || event.altKey) return;
            const key = event.key.toLowerCase();
            const shortcut = (event.ctrlKey || event.metaKey) && key === 'k';
            const slash = key === '/' && !(event.ctrlKey || event.metaKey || event.target.closest?.('input,textarea,select,[contenteditable]:not([contenteditable=false])'));
            if (shortcut || slash) {
                if (document.querySelector('dialog[open]')) return;
                event.preventDefault();
                openCommands();
            }
        });
    });
})();

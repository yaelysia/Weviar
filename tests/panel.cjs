'use strict';
const fs = require('node:fs');
const vm = require('node:vm');

// 只模拟 nodes.js 和 management.js 用到的元素接口。
function element(tag = 'div') {
    return {
        tag, children: [], hidden: false, scrollTop: 0, dataset: {}, textContent: '', className: '', classList: {toggle() {}, add() {}},
        style: {setProperty(name, value) { this[name] = value; }},
        append(...nodes) { this.children.push(...nodes); },
        after() {},
        replaceChildren(...nodes) { this.children = nodes; this.replacements = (this.replacements || 0) + 1; },
        setAttribute(name, value) { this[name] = value; },
        removeAttribute(name) { delete this[name]; },
        toggleAttribute(name, on) { if (on) this[name] = ''; else delete this[name]; },
        querySelector(selector) { return this.querySelectorAll(selector)[0] || null; },
        querySelectorAll(selector) {
            if (!selector.startsWith('.')) return [];
            return this.children.filter(child => typeof child === 'object').flatMap(child =>
                [...(child.className.split(' ').includes(selector.slice(1)) ? [child] : []), ...child.querySelectorAll(selector)]);
        },
        addEventListener(name, listener) { this['on' + name] = listener; }
    };
}

function content(node, separator = '') {
    if (typeof node !== 'object') return String(node);
    return [node.textContent, ...node.children.map(child => content(child, separator))].join(separator);
}

// 载入完整面板，复用真实的列表更新、元素构造和格式化逻辑。
function panel(globals = {}) {
    const elements = new Map();
    function get(id) {
        if (!elements.has(id)) elements.set(id, element());
        return elements.get(id);
    }
    const toasts = [];
    const context = vm.createContext({
        storageView: {}, ...globals,
        document: {hidden: true, getElementById: get, createElement: element, addEventListener() {}, dispatchEvent() {}},
        location: {origin: 'http://localhost', hash: ''}, setInterval() {}, performance,
        TypeError, TextDecoder, atob: globalThis.atob,
        WeviarUI: {...require('../console-ui.js'), confirm: async () => true, setCommands() {}, toast: (...args) => toasts.push(args),
            icon: name => element('svg ' + name), thread: () => element('thread'), color: () => '', registerDevices() {}, hand: () => null, assistantReady: () => false,
            state(label, tone) { const node = element('state'); node.textContent = label; node.dataset.tone = tone; return node; },
            dev(id, name) { const node = element('dev'); node.textContent = name; return node; }, meter: () => element('meter'), side: {key: null, close() {}}}
    });
    Object.assign(context.WeviarUI, context.WeviarUI.consoleElements(context.document));
    vm.runInContext(fs.readFileSync('nodes.js', 'utf8'), context);
    const run = script => vm.runInContext(script, context);
    return {context, run, get, toasts};
}
module.exports = {panel, content};

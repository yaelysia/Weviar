'use strict';
const {controls, content, loadScripts} = require('./frontend.cjs');

// 载入完整面板，复用真实的列表更新、元素构造和格式化逻辑。
function panel(globals = {}) {
    const {$: get, document, node: element} = controls();
    document.hidden = true;
    const toasts = [];
    const context = {
        storageView: {}, ...globals,
        document,
        location: {origin: 'http://localhost', hash: ''}, setInterval() {}, performance,
        TypeError, TextDecoder, atob: globalThis.atob,
        WeviarUI: {...require('../console-ui.js'), confirm: async () => true, setCommands() {}, toast: (...args) => toasts.push(args),
            icon: name => element('svg ' + name), thread: () => element('thread'), color: () => '', registerDevices() {}, hand: () => null, assistantReady: () => false,
            state(label, tone) { const node = element('state'); node.textContent = label; node.dataset.tone = tone; return node; },
            dev(id, name) { const node = element('dev'); node.textContent = name; return node; }, meter: () => element('meter'), side: {key: null, close() {}}}
    };
    Object.assign(context.WeviarUI, context.WeviarUI.consoleElements(context.document));
    const run = loadScripts(context, 'nodes.js');
    return {context, run, get, toasts};
}
module.exports = {panel, content};

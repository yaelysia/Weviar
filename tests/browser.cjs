const assert = require('node:assert/strict');
const {spawnSync} = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {pathToFileURL} = require('node:url');
const test = require('node:test');

// Executed in the page before its scripts. Only the scenario owns the fake network.
async function runScenario(exercise) {
    const errors = [];
    addEventListener('error', e => errors.push(e.message || 'asset error'));
    addEventListener('unhandledrejection', e => errors.push(String(e.reason)));
    const id = name => document.getElementById(name);
    const section = prefix => name => id(prefix + '-' + name);
    const shown = node => Boolean(node && node.offsetParent !== null);
    // 生产代码会捕获 fetch 失败，夹具里的断言仍须让用例失败。
    function check(ok, message) {
        if (ok) return;
        const error = Error(message);
        errors.push(error.stack);
        throw error;
    }
    const tick = (ms = 0) => new Promise(resolve => setTimeout(resolve, ms));
    const wait = (attempts = 100, delay = 10, describe = why => why) => async (condition, why) => {
        for (let i = 0; i < attempts; i++) {
            if (condition()) return;
            await tick(delay);
        }
        throw Error(describe(why || String(condition)));
    };
    const nav = key => document.querySelector('#main-nav [data-key=' + key + ']').click();
    const agentItem = title => [...id('agents-list').querySelectorAll('.item')].find(row => row.querySelector('b').textContent === title);
    const find = (root, label, visible = false) => [...root.querySelectorAll('button,a')]
        .find(item => item.textContent.trim() === label && (!visible || shown(item)));
    const click = (root, label, visible = false) => {
        const button = find(root, label, visible);
        check(button && !button.disabled, '找不到可用的按钮：' + label);
        button.click();
    };
    const press = (root, label) => click(root, label, true);
    const ready = () => new Promise(resolve => document.addEventListener('DOMContentLoaded', resolve, {once: true}));
    const loaded = () => new Promise(resolve => addEventListener('load', resolve, {once: true}));
    const httpError = (status, error, fields) => new Response(JSON.stringify({error, ...fields}), {status});
    function panelApi(handle) {
        window.fetch = async (url, options = {}) => {
            check(url === '/api/nodes', 'Unexpected node endpoint ' + url);
            if (options.body) check(options.method === 'POST' && options.headers['X-Workbench-Node'] === 'fixture', 'Missing node API headers');
            const data = await handle(options.body ? JSON.parse(options.body) : undefined, options);
            return data instanceof Response ? data : new Response(JSON.stringify(data));
        };
    }
    function consoleApi(handle) {
        window.fetch = async (url, options = {}) => {
            const data = await handle(new URL(url, 'https://fixture.invalid'), options.body ? JSON.parse(options.body) : undefined, url);
            return {ok: true, json: async () => data};
        };
    }
    function panelEvents() {
        let current;
        window.EventSource = class {
            constructor() { current = this.handlers = {}; }
            addEventListener(name, handler) { this.handlers[name] = handler; }
            close() {}
        };
        return (name, value) => current[name]({data: JSON.stringify(value)});
    }
    try {
        await exercise({id, section, shown, check, tick, wait, find, click, press, ready, loaded,
            nav, agentItem, httpError, panelApi, consoleApi, panelEvents});
    } catch (error) {
        if (errors.at(-1) !== error.stack) errors.push(error.stack || String(error));
    }
    if (!document.body) await ready();
    const result = errors.length ? 'UI_FAIL ' + errors.join('\n') : 'UI_PASS';
    if (window.reportReload) return window.reportReload(errors.length ? result : 'CONSOLE_PASS');
    document.body.textContent = result;
    if (parent !== window) parent.postMessage(result, '*');
}

function pageTest(title, exercise, options = {}) {
    test(title, t => browserCheck(t, exercise, options));
}

function browserCheck(t, exercise, {claude, narrow, reload, budget = 14000, timeout = 35000}) {
    const file = claude ? 'cc.html' : 'nodes.html';
    const bins = process.env.CHROME_BIN ? [process.env.CHROME_BIN] : ['google-chrome','chromium','chromium-browser'];
    const chrome = bins.find(bin => process.platform === 'win32' && path.isAbsolute(bin)
        ? fs.existsSync(bin) : spawnSync(bin,['--version'],{encoding:'utf8'}).status === 0);
    assert.ok(chrome, 'Chrome or Chromium required');
    const dir = fs.mkdtempSync(path.join(os.tmpdir(),'wevia-console-ui-'));
    t.after(()=>fs.rmSync(dir,{recursive:true,force:true}));
    const root = path.resolve(__dirname,'..');
    const vendor = ['markdown-it.min.js', 'xterm.js', 'xterm.css'];
    let html = fs.readFileSync(path.join(root, file), 'utf8').replace(
        /(href|src)="\/(?:(?:assets|vendor)\/)?([^"/]+)"/g, (_, attr, name) => {
            const asset = path.join(root, vendor.includes(name) ? 'vendor' : '', name);
            return `${attr}="${pathToFileURL(asset).href}"`;
        });
    if (claude) {
        html = html.replace(/<!-- standalone -->[\s\S]*?<!-- \/standalone -->/g, '')
            .replace('<body>', '<body class="wevia-node-claude" data-native-history="available" ' +
                'data-native-rename="available" data-native-fork="available" data-execution-device="执行设备测试">');
    }
    const harness = '<script>(' + runScenario + ')(' + exercise + ')</script>';
    let page = path.join(dir,'index.html');
    fs.writeFileSync(page,html.replace('<head>','<head>'+harness));
    if (reload) {
        // Preserve sessionStorage across a real navigation without a virtual clock.
        const result = spawnSync(process.execPath, [path.join(root, 'tools/test-node-browser.cjs'), '--console-reload', page],
            {encoding: 'utf8', timeout, env: {...process.env, CHROME_BIN: chrome}});
        assert.ifError(result.error);
        assert.equal(result.status, 0, result.stderr);
        return;
    }
    if (narrow) {
        const child = pathToFileURL(page).href;
        page = path.join(dir,'viewport.html');
        // Headless Chrome enforces a minimum outer window width. An iframe
        // gives the actual application a measured 360px layout viewport.
        fs.writeFileSync(page, `<!doctype html><body>
            <iframe id="viewport" width="360" height="860" style="border:0" src="${child}"></iframe>
            <script>addEventListener("message", e => {
                if (e.source === document.getElementById("viewport").contentWindow) document.body.textContent = e.data;
            });</script></body>`);
    }
    const {stdout,stderr,status,error} = spawnSync(chrome,['--headless','--no-sandbox','--disable-gpu','--disable-dev-shm-usage','--force-prefers-reduced-motion',
        '--window-size=1440,960','--user-data-dir='+path.join(dir,'profile'),'--virtual-time-budget='+budget,'--dump-dom',pathToFileURL(page).href],
        {encoding:'utf8',timeout});
    assert.ifError(error);
    assert.equal(status, 0, stderr);
    assert.match(stdout.slice(stdout.lastIndexOf('<body')), /<body[^>]*>UI_PASS<\/body>/);
}
module.exports = {pageTest};

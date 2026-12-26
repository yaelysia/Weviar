// Real-time Chrome checks for the running ZIP and navigation across a reload.
const assert = require('node:assert/strict');
const {spawn, spawnSync} = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const [origin, directory, filename, nodeName] = process.argv.slice(2);
const reload = origin === '--console-reload';
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
const deadline = Date.now() + 60000;
const failures = [], pending = new Map();
let chrome, socket, profile, stderr = '', nextId = 0, launchError;

async function waitFor(label, condition, timeout = 15000) {
    const until = Math.min(deadline, Date.now() + timeout);
    while (Date.now() < until) {
        if (launchError) throw launchError;
        if (chrome && (chrome.exitCode !== null || chrome.signalCode !== null)) throw new Error('Chrome exited before ' + label);
        if (failures.length) throw new Error(failures.join('\n'));
        const result = await condition();
        if (result) return result;
        await delay(100);
    }
    throw new Error('Timed out waiting for ' + label);
}

function cdp(method, params = {}) {
    return new Promise((resolve, reject) => {
        const id = ++nextId;
        const timer = setTimeout(() => { pending.delete(id); reject(new Error('CDP timeout: ' + method)); }, 5000);
        pending.set(id, {resolve, reject, timer});
        socket.send(JSON.stringify({id, method, params}));
    });
}

async function evaluate(expression) {
    const result = await cdp('Runtime.evaluate', {expression, returnByValue: true, awaitPromise: true});
    if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text);
    return result.result.value;
}

async function main() {
    try {
        assert(Number(process.versions.node.split('.')[0]) >= 24, 'The browser smoke requires Node.js 24 or newer.');
        assert(directory && (reload || (origin && filename && nodeName)), 'Usage: node test-node-browser.cjs ORIGIN DIRECTORY FILENAME NODE_NAME');
        const binary = [process.env.CHROME_BIN, 'google-chrome', 'chromium', 'chromium-browser']
            .filter(Boolean).find(candidate => process.platform === 'win32' && path.isAbsolute(candidate)
                ? fs.existsSync(candidate) : spawnSync(candidate, ['--version'], {timeout: 5000}).status === 0);
        assert(binary, 'Chrome is required for --browser (set CHROME_BIN to its executable).');
        profile = fs.mkdtempSync(path.join(path.dirname(directory), 'browser-profile-'));
        chrome = spawn(binary, ['--headless', '--no-sandbox', '--disable-gpu', '--disable-dev-shm-usage',
            '--no-first-run', '--no-default-browser-check', '--window-size=1280,900',
            '--remote-debugging-address=127.0.0.1', '--remote-debugging-port=0', '--user-data-dir=' + profile, 'about:blank'],
        {detached: process.platform !== 'win32', windowsHide: true, stdio: ['ignore', 'ignore', 'pipe']});
        chrome.once('error', error => { launchError = error; });
        chrome.stderr.on('data', data => { stderr = (stderr + data).slice(-8000); });
        const portFile = path.join(profile, 'DevToolsActivePort');
        const port = await waitFor('Chrome debugging port', () => fs.existsSync(portFile) && fs.readFileSync(portFile, 'utf8').split('\n')[0]);
        const targets = await fetch(`http://127.0.0.1:${port}/json/list`, {signal: AbortSignal.timeout(5000)}).then(r => r.json());
        const target = targets.find(item => item.type === 'page');
        assert(target, 'Chrome did not create a page.');
        socket = new WebSocket(target.webSocketDebuggerUrl);
        await new Promise((resolve, reject) => {
            const timer = setTimeout(() => reject(new Error('Chrome WebSocket did not open.')), 5000);
            socket.addEventListener('open', () => { clearTimeout(timer); resolve(); }, {once: true});
            socket.addEventListener('error', () => { clearTimeout(timer); reject(new Error('Chrome WebSocket failed.')); }, {once: true});
        });
        let report;
        socket.addEventListener('message', event => {
            const message = JSON.parse(event.data);
            const request = pending.get(message.id);
            if (request) {
                pending.delete(message.id);
                clearTimeout(request.timer);
                if (message.error) request.reject(new Error(JSON.stringify(message.error)));
                else request.resolve(message.result);
            }
            const data = message.params;
            if (reload && message.method === 'Runtime.bindingCalled' && data.name === 'reportReload') report = data.payload;
            if (message.method === 'Runtime.exceptionThrown') failures.push(data.exceptionDetails.exception?.description || data.exceptionDetails.text);
            if (message.method === 'Runtime.consoleAPICalled' && data.type === 'error') failures.push('console.error: ' + data.args.map(arg => arg.value ?? arg.description).join(' '));
            if (message.method === 'Network.responseReceived' && ['Document', 'Script', 'Stylesheet', 'Fetch', 'XHR', 'EventSource'].includes(data.type)
                && data.response.status >= 400) failures.push(`HTTP ${data.response.status}: ${data.response.url}`);
            if (message.method === 'Network.loadingFailed' && !data.canceled) failures.push(`${data.type}: ${data.errorText}`);
        });
        await cdp('Runtime.enable');
        await cdp('Page.enable');
        await cdp('Network.enable');
        if (reload) {
            // Keep one real tab and its sessionStorage across location.reload().
            // A binding survives the navigation without polling the destroyed context.
            await cdp('Runtime.addBinding', {name:'reportReload'});
            const page = require('node:url').pathToFileURL(directory).href;
            const navigation = await cdp('Page.navigate', {url:page});
            assert(!navigation.errorText, navigation.errorText);
            assert.equal(await waitFor('terminal reload and receipts', () => report), 'CONSOLE_PASS');
            assert.deepEqual(failures, []);
            return;
        }
        const navigation = await cdp('Page.navigate', {url: origin + '/'});
        assert(!navigation.errorText, navigation.errorText);
        const files = '#main-nav [data-key="storage"]';
        await waitFor('the homepage to display this node', () => evaluate(`
            document.querySelector('#host-name')?.textContent === ${JSON.stringify(nodeName)} &&
            document.querySelector('#current-device')?.dataset.tone === 'good' &&
            document.querySelector('#current-device')?.getClientRects().length > 0 &&
            document.querySelector(${JSON.stringify(files)})?.getClientRects().length > 0`));
        await evaluate(`document.querySelector(${JSON.stringify(files)}).click()`);
        const edit = '#storage-panes .fx-path button[aria-label="输入路径"]';
        await waitFor('the storage page and its directory control', () => evaluate(`
            document.querySelector('#storage-view')?.hidden === false &&
            document.querySelector(${JSON.stringify(edit)})?.getClientRects().length > 0`));
        await evaluate(`(() => {
            document.querySelector(${JSON.stringify(edit)}).click();
            const input = document.querySelector('#storage-panes .fx-path input[aria-label="输入路径"]');
            input.value = ${JSON.stringify(directory)};
            input.dispatchEvent(new KeyboardEvent('keydown', {key: 'Enter', bubbles: true}));
        })()`);
        await waitFor('the fixture file in the requested directory', () => evaluate(`
            [...document.querySelectorAll('#storage-panes [data-path]')].some(row =>
                row.dataset.path === ${JSON.stringify(path.join(directory, filename))} &&
                row.querySelector('.fx-name')?.textContent === ${JSON.stringify(filename)} && row.getClientRects().length > 0)`));
        assert.deepEqual(failures, [], 'The packaged page reported browser errors.');
        console.log('Packaged browser smoke passed: node information and local directory browsing.');
    } catch (error) {
        console.error(error.stack || error);
        if (socket && socket.readyState === WebSocket.OPEN) {
            try { console.error('Page:', JSON.stringify(await evaluate(`({url: location.href, text: document.body?.innerText.slice(0, 6000)})`))); }
            catch (diagnosticError) { console.error('Page diagnostics:', diagnosticError.message); }
        }
        if (failures.length) console.error('Browser errors:', failures.join('\n'));
        if (stderr) console.error('Chrome stderr:', stderr);
        process.exitCode = 1;
    } finally {
        if (process.platform === 'win32' && socket?.readyState === WebSocket.OPEN) {
            socket.send(JSON.stringify({id: ++nextId, method:'Browser.close'}));
        }
        socket?.close();
        for (const request of pending.values()) clearTimeout(request.timer);
        if (chrome?.pid) {
            const stop = signal => {
                if (process.platform === 'win32') {
                    if (chrome.exitCode === null && chrome.signalCode === null) chrome.kill(signal);
                    return;
                }
                try { process.kill(-chrome.pid, signal); } catch (error) { if (error.code !== 'ESRCH') throw error; }
            };
            if (process.platform !== 'win32') stop('SIGTERM');
            if (chrome.exitCode === null && chrome.signalCode === null) {
                await Promise.race([new Promise(resolve => chrome.once('exit', resolve)), delay(2000)]);
            }
            stop('SIGKILL');
        }
        if (profile) fs.rmSync(profile, {recursive: true, force: true, maxRetries: 5});
    }
}

main().catch(error => { console.error(error); process.exitCode = 1; });

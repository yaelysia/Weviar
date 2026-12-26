/* Bounded Android control. One saved request ID, no automatic input replay. */
(function (root) {
    'use strict';
    const id = () => root.crypto.randomUUID().replace(/-/g, '');
    const key = target => 'weviar.android.input.' + [target.device, target.member, target.incarnation].join('.');
    const reasons = {
        accessibility_not_granted: '先在手机上授权织域的无障碍服务。',
        sharing_disabled: '手机还没有开放控制，在手机的织域里打开。', locked: '手机已锁定，先解锁。', screen_off: '手机屏幕关着，先点亮。',
        accessibility_not_connected: '正在等手机的无障碍服务连接。',
        screenshot_secure_window: '系统禁止截取这个窗口。', screenshot_geometry_mismatch: '截图尺寸和窗口对不上。',
        geometry_changed_during_capture: '截图时窗口变了，重新读取屏幕。'
    };
    function screenPoint(image, display, point, rect) {
        const m = image?.image_to_screen;
        if (!Array.isArray(m) || m.length !== 6 || !m.every(Number.isFinite)
            || !(image.width > 0 && image.height > 0 && rect.width > 0 && rect.height > 0)) {
            throw new Error('这张截图不能用来点击，重新读取屏幕。');
        }
        const x = (point.x - rect.left) * image.width / rect.width;
        const y = (point.y - rect.top) * image.height / rect.height;
        if (x < 0 || y < 0 || x >= image.width || y >= image.height) throw new Error('点击不在截图内。');
        const sx = m[0] * x + m[2] * y + m[4], sy = m[1] * x + m[3] * y + m[5];
        if (![sx, sy].every(Number.isFinite) || sx < 0 || sy < 0 || sx >= display.width || sy >= display.height) {
            throw new Error('这个位置已经无效，重新读取屏幕。');
        }
        return {x: sx, y: sy};
    }
    class Controller {
        constructor(call, options = {}) {
            this.call = call;
            this.makeId = options.makeId || id;
            this.storage = options.storage;
            this.changed = options.changed || (() => {});
            this.epoch = 0;
            this.sessionEpoch = 0;
            this.statusRequest = 0;
            this.receiptRequest = 0;
            this.opening = false;
            this.busy = false;
            this.closing = false;
        }
        select(target) {
            this.epoch++;
            this.target = {...target};
            this.session = null; this.observation = null; this.platform = null; this.last = null;
            this.busy = false; this.closing = false; this.opening = false; this.message = '';
            try { this.last = JSON.parse(this.storage?.getItem(key(target)) || 'null'); } catch {}
            if (this.last?.state === 'submitting') this.last.state = 'unknown';
            this.changed();
        }
        invalidate() {
            this.epoch++;
            this.session = null; this.observation = null; this.target = null;
            this.busy = false; this.closing = false; this.opening = false;
            this.message = '手机的连接已经变化，从设备页重新打开。之前的操作没有重发。';
            this.changed();
        }
        saveLast() {
            if (this.target && this.last) {
                try { this.storage?.setItem(key(this.target), JSON.stringify({
                    request_id: this.last.request_id, state: this.last.state
                })); } catch {}
            }
        }
        async invoke(operation, params = {}) {
            if (!this.target) throw new Error('请重新选择设备。');
            const epoch = this.epoch, target = {...this.target};
            const response = await this.call(operation, {device: target.device, connection: target.connection, ...params});
            if (epoch !== this.epoch) throw new Error('手机的连接已经变化，控制没有恢复。');
            return response;
        }
        async status() {
            if (this.opening || this.closing) throw new Error('正在开始或停止控制，稍等一下。');
            const sessionEpoch = this.sessionEpoch;
            const request = ++this.statusRequest;
            const value = await this.invoke('android.control.status');
            if (sessionEpoch !== this.sessionEpoch || request !== this.statusRequest) return value;
            if (value.status === 'error') throw new Error(value.error?.message || '控制状态查询失败。');
            const session = value.active && value.owned ? value.session_id : null;
            if (session !== this.session) this.observation = null;
            this.session = session; this.platform = value.platform; this.remoteBusy = value.busy;
            const reason = value.platform?.reason;
            this.message = value.active && !value.owned ? '另一台设备正在控制这部手机。' : reasons[reason] || reason || '';
            this.changed();
            return value;
        }
        async open() {
            if (this.busy || this.closing) throw new Error('请等待当前控制操作结束。');
            this.sessionEpoch++; this.opening = true;
            this.busy = true; this.changed();
            const epoch = this.epoch;
            try {
                const value = await this.invoke('android.control.open', {request_id: this.makeId()});
                if (value.status === 'error') throw new Error(value.error?.message || '不确定控制有没有开始，重新查询状态。');
                this.session = value.session_id; this.observation = null; this.message = '';
                return value;
            } catch (error) {
                if (epoch === this.epoch) this.message = error.message + ' 没有自动重试，可以重新查询状态。';
                throw error;
            } finally { if (epoch === this.epoch) { this.opening = false; this.busy = false; this.changed(); } }
        }
        async close() {
            if (!this.session || this.closing) return;
            const session = this.session, epoch = this.epoch;
            this.sessionEpoch++;
            this.session = null; this.observation = null; this.closing = true; this.changed();
            try {
                const value = await this.invoke('android.control.close', {session_id: session, request_id: this.makeId()});
                if (value.status === 'error') throw new Error(value.error?.message || '不确定控制有没有停止，重新查询状态。');
                this.message = '控制已停止。';
                return value;
            } finally { if (epoch === this.epoch) { this.closing = false; this.changed(); } }
        }
        async inspect() {
            if (this.busy || this.closing) throw new Error('请等待当前控制操作结束。');
            this.busy = true; this.changed();
            const epoch = this.epoch, sessionEpoch = this.sessionEpoch;
            try {
                const value = await this.invoke('android.screen.inspect', {max_nodes: 300, max_depth: 16, screenshot: true});
                if (value.status === 'error') throw new Error(value.error?.message || '没有读到屏幕。');
                if (sessionEpoch === this.sessionEpoch) { this.observation = value; this.message = ''; }
                return value;
            } finally { if (epoch === this.epoch) { this.busy = false; this.changed(); } }
        }
        async execute(action) {
            if (this.busy || this.closing) throw new Error('上一次操作还没有结束。');
            if (!this.session || !this.observation?.observation_id) throw new Error('先开始控制，再读取屏幕。');
            if (action.kind === 'set_text' && (typeof action.text !== 'string' ||
                action.text.includes('\0') || new TextEncoder().encode(action.text).length > 16384))
                throw new Error('输入文字不能包含空字符或超过 16384 个 UTF-8 字节。');
            const session = this.session, epoch = this.epoch, requestId = this.makeId();
            const observationId = this.observation.observation_id;
            this.last = {request_id: requestId, state: 'submitting'};
            this.saveLast(); this.busy = true; this.changed();
            try {
                const value = await this.invoke('android.input.execute', {
                    request_id: requestId, session_id: session, observation_id: observationId,
                    actions: [action], observe_after: {max_nodes: 300, max_depth: 16, screenshot: true}
                });
                this.last = {request_id: requestId, state: value.state, result: value};
                this.saveLast();
                if (this.session === session) this.observation = value.observation || null;
                this.message = value.error?.message || '';
                return value;
            } catch (error) {
                if (epoch === this.epoch) {
                    this.last = {request_id: requestId, state: 'unknown', error: error.message};
                    this.saveLast(); this.observation = null;
                    this.message = '不确定这次操作有没有执行，先核对上次操作。没有重发。';
                }
                throw error;
            } finally { if (epoch === this.epoch) { this.busy = false; this.changed(); } }
        }
        async receipt() {
            if (!this.last?.request_id) throw new Error('还没有操作过。');
            if (this.last.state === 'submitting') throw new Error('操作正在提交，请稍候再核对。');
            const original = this.last.request_id, query = ++this.receiptRequest;
            const value = await this.invoke('android.input.receipt', {original_request_id: original});
            if (this.last?.request_id !== original) return value;
            const state = value.state === 'completed' ? (value.result?.state || value.error?.execution) : value.state;
            const confirmed = ['not_started','submitted','system_completed','cancelled','failed'];
            if (query !== this.receiptRequest && !confirmed.includes(state)) return value;
            if (value.status === 'error') throw new Error('核对失败，已保留原操作记录。' + (value.error?.message || ''));
            if (value.original_request_id !== original || ![...confirmed, 'unknown','not_found'].includes(state))
                throw new Error('回执与原操作不符，已保留原操作记录。');
            if (confirmed.includes(this.last.state) && state !== this.last.state) return value;
            this.last = {request_id: original, state, result: value};
            this.message = value.error?.message || value.result?.error?.message || '';
            this.saveLast(); this.changed();
            // A historical receipt never restores a session or an actionable observation.
            return value;
        }
    }

    function create(options) {
        const doc = options.document || root.document;
        const dialog = doc.getElementById('android-control-dialog');
        const get = name => doc.getElementById('android-' + name);
        let selected = '';
        let renderedObservation;
        const model = new Controller(options.call, {storage: options.storage || root.sessionStorage, changed: render});
        const labels = {submitting:'正在提交',not_started:'没有执行',submitted:'已交给手机',system_completed:'已完成',
            cancelled:'已停止',failed:'失败',unknown:'待核对',not_found:'没有记录',completed:'已完成'};
        function run(action) {
            Promise.resolve().then(action).catch(error => { model.message = error.message; render(); });
        }
        function render() {
            if (!dialog) return;
            const observation = model.observation, has = Boolean(model.session && observation?.observation_id);
            get('status').textContent = model.message || (model.session ? '正在控制这部手机。操作完成后，看屏幕确认效果。' : '还没有开始控制。');
            get('open').disabled = !model.target || model.busy || model.closing || Boolean(model.session)
                || model.platform?.available === false;
            get('stop').disabled = !model.session || model.closing;
            get('refresh').disabled = !model.target || model.busy || model.closing;
            get('query-status').disabled = !model.target || model.opening || model.closing;
            get('dismiss').disabled = model.opening || model.closing;
            get('receipt').disabled = !model.target || !model.last?.request_id || model.last.state === 'submitting';
            get('last').textContent = model.last ? '上次操作：' + (labels[model.last.state] || model.last.state || '未知') + '，编号 ' + model.last.request_id : '还没有操作过';
            get('observation').textContent = observation
                ? ['屏幕编号 ' + observation.observation_id, '方向 ' + observation.display?.rotation + '°',
                    observation.unstable ? '画面还在变化' : '', observation.partial ? '只读到一部分元素' : '', observation.truncated ? '元素太多，没有列全' : ''].filter(Boolean).join('，')
                : '';
            const changedObservation = renderedObservation !== observation;
            const picture = get('image'), image = observation?.image;
            if (changedObservation) {
                if (image?.data && /^image\/(png|jpeg|webp|gif)$/.test(image.media_type)) {
                    const src = 'data:' + image.media_type + ';base64,' + image.data;
                    if (picture.src !== src) picture.src = src;
                    picture.hidden = false;
                } else {
                    picture.removeAttribute('src'); picture.hidden = true;
                }
            }
            get('image-note').textContent = image?.data ? '点截图就是点手机屏幕上的同一处。'
                : observation ? (reasons[observation.image_error] || observation.image_error || '没有截图。') + '可以用旁边列出的元素操作。' : '先读取屏幕，再操作。';
            const select = get('nodes'), previous = selected;
            const nodes = observation?.nodes || [];
            if (changedObservation) {
                select.replaceChildren();
                for (const node of nodes) {
                    const option = doc.createElement('option');
                    option.value = node.node_ref;
                    option.textContent = [node.text || node.content_description || node.description || node.view_id || node.class_name || '元素',
                        node.clickable ? '可点击' : '', node.editable ? '可输入' : ''].filter(Boolean).join('，').slice(0, 220);
                    select.append(option);
                }
                selected = nodes.some(node => node.node_ref === previous) ? previous : (nodes[0]?.node_ref || '');
                select.value = selected;
                renderedObservation = observation;
            }
            for (const name of ['click','long-click','forward','backward','set-text']) {
                get(name).disabled = !has || !selected || model.busy || model.closing;
            }
            for (const name of ['back','home','recents']) get(name).disabled = !has || model.busy || model.closing;
        }
        const bind = (name, action) => get(name).addEventListener('click', () => run(action));
        bind('open', () => model.open()); bind('stop', () => model.close());
        bind('refresh', () => model.inspect()); bind('query-status', () => model.status()); bind('receipt', () => model.receipt());
        bind('click', () => model.execute({kind:'click',node_ref:selected}));
        bind('long-click', () => model.execute({kind:'long_click',node_ref:selected}));
        bind('forward', () => model.execute({kind:'scroll',node_ref:selected,direction:'forward'}));
        bind('backward', () => model.execute({kind:'scroll',node_ref:selected,direction:'backward'}));
        bind('set-text', () => model.execute({kind:'set_text',node_ref:selected,text:get('text').value}));
        for (const action of ['back','home','recents']) bind(action, () => model.execute({kind:'navigate',action}));
        get('nodes').addEventListener('change', () => { selected = get('nodes').value; render(); });
        get('image').addEventListener('click', event => run(() => {
            const observation = model.observation;
            const point = screenPoint(observation?.image, observation?.display,
                {x:event.clientX,y:event.clientY},get('image').getBoundingClientRect());
            return model.execute({kind:'tap',...point});
        }));
        get('dismiss').addEventListener('click', () => {
            if (model.session) run(async () => { await model.close(); dialog.close(); });
            else dialog.close();
        });
        dialog.addEventListener('cancel', event => {
            if (model.opening || model.closing) { event.preventDefault(); return; }
            if (model.session) { event.preventDefault(); run(async () => { await model.close(); dialog.close(); }); }
        });
        doc.addEventListener('wevia-connections-invalidated', event => {
            if (event.detail?.has(model.target?.device)) model.invalidate();
        });
        return {open(target) {
            model.select(target); get('title').textContent = '控制 ' + target.name;
            if (!dialog.open) dialog.showModal();
            run(() => model.status());
        }, model};
    }
    const exported = {Controller, screenPoint, create};
    if (typeof module === 'object' && module.exports) module.exports = exported;
    root.WeviarAndroidControl = exported;
})(globalThis);

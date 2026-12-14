/* Bounded Android control. One saved request ID, no automatic input replay. */
(function (root) {
    'use strict';
    const id = () => root.crypto.randomUUID().replace(/-/g, '');
    const key = target => 'weviar.android.input.' + [target.device, target.member, target.incarnation].join('.');
    const reasons = {
        accessibility_not_granted: '请在手机上授权织域无障碍服务。',
        sharing_disabled: '手机尚未开放控制。', locked: '手机已锁定。', screen_off: '屏幕已关闭。',
        accessibility_not_connected: '等待手机无障碍服务连接。',
        screenshot_secure_window: '系统禁止截取此窗口。', screenshot_geometry_mismatch: '截图尺寸与窗口不匹配。',
        geometry_changed_during_capture: '截图期间窗口发生变化，请重新观察。'
    };
    function screenPoint(image, display, point, rect) {
        const m = image?.image_to_screen;
        if (!Array.isArray(m) || m.length !== 6 || !m.every(Number.isFinite)
            || !(image.width > 0 && image.height > 0 && rect.width > 0 && rect.height > 0)) {
            throw new Error('截图坐标变换不可用，请重新观察。');
        }
        const x = (point.x - rect.left) * image.width / rect.width;
        const y = (point.y - rect.top) * image.height / rect.height;
        if (x < 0 || y < 0 || x >= image.width || y >= image.height) throw new Error('点击不在截图内。');
        const sx = m[0] * x + m[2] * y + m[4], sy = m[1] * x + m[3] * y + m[5];
        if (![sx, sy].every(Number.isFinite) || sx < 0 || sy < 0 || sx >= display.width || sy >= display.height) {
            throw new Error('截图位置已无效，请重新观察。');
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
            this.message = '成员或连接已变化，请从设备页重新打开。原输入编号仍保留，未重放。';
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
            if (epoch !== this.epoch) throw new Error('设备连接已变化；旧响应没有恢复控制会话。');
            return response;
        }
        async status() {
            if (this.opening || this.closing) throw new Error('请等待会话开关操作结束。');
            const sessionEpoch = this.sessionEpoch;
            const request = ++this.statusRequest;
            const value = await this.invoke('android.control.status');
            if (sessionEpoch !== this.sessionEpoch || request !== this.statusRequest) return value;
            if (value.status === 'error') throw new Error(value.error?.message || '控制状态查询失败。');
            const session = value.active && value.owned ? value.session_id : null;
            if (session !== this.session) this.observation = null;
            this.session = session; this.platform = value.platform; this.remoteBusy = value.busy;
            const reason = value.platform?.reason;
            this.message = value.active && !value.owned ? '控制会话已由其他成员持有。' : reasons[reason] || reason || '';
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
                if (value.status === 'error') throw new Error(value.error?.message || '开启结果未知，请查询会话状态。');
                this.session = value.session_id; this.observation = null; this.message = '';
                return value;
            } catch (error) {
                if (epoch === this.epoch) this.message = error.message + ' 可查询会话状态，未自动重试。';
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
                if (value.status === 'error') throw new Error(value.error?.message || '关闭结果未知，请查询会话状态。');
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
                if (value.status === 'error') throw new Error(value.error?.message || '观察失败。');
                if (sessionEpoch === this.sessionEpoch) { this.observation = value; this.message = ''; }
                return value;
            } finally { if (epoch === this.epoch) { this.busy = false; this.changed(); } }
        }
        async execute(action) {
            if (this.busy || this.closing) throw new Error('当前输入尚未结束。');
            if (!this.session || !this.observation?.observation_id) throw new Error('请先开启控制并读取当前屏幕。');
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
                    this.message = '输入结果未知，请查询原回执；没有重新发送。';
                }
                throw error;
            } finally { if (epoch === this.epoch) { this.busy = false; this.changed(); } }
        }
        async receipt() {
            if (!this.last?.request_id) throw new Error('尚无输入请求编号。');
            const original = this.last.request_id;
            const value = await this.invoke('android.input.receipt', {original_request_id: original});
            if (this.last?.request_id !== original) return value;
            this.last = {request_id: original, state: value.result?.state || value.error?.execution || value.state, result: value};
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
        const labels = {submitting:'正在提交',not_started:'未执行',submitted:'已提交系统',system_completed:'系统已完成',
            cancelled:'系统已取消',failed:'执行失败',unknown:'结果未知',not_found:'未找到回执',completed:'回执已完成'};
        function run(action) {
            Promise.resolve().then(action).catch(error => { model.message = error.message; render(); });
        }
        function render() {
            if (!dialog) return;
            const observation = model.observation, has = Boolean(model.session && observation?.observation_id);
            get('status').textContent = model.message || (model.session ? '控制会话已开启；系统完成与业务效果分别核对。' : '尚未开启控制会话。');
            get('open').disabled = !model.target || model.busy || model.closing || Boolean(model.session)
                || model.platform?.available === false;
            get('stop').disabled = !model.session || model.closing;
            get('refresh').disabled = !model.target || model.busy || model.closing;
            get('query-status').disabled = !model.target || model.opening || model.closing;
            get('dismiss').disabled = model.opening || model.closing;
            get('receipt').disabled = !model.target || !model.last?.request_id;
            get('last').textContent = model.last ? (labels[model.last.state] || model.last.state || '未知') + ' · ' + model.last.request_id : '尚无输入回执';
            get('observation').textContent = observation
                ? [observation.observation_id, '方向 ' + observation.display?.rotation + '°',
                    observation.unstable ? '画面变化中' : '', observation.partial ? '部分结果' : '', observation.truncated ? '树已截断' : ''].filter(Boolean).join(' · ')
                : '先读取屏幕，再执行输入。';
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
            get('image-note').textContent = image?.data ? '点击截图会按本次图像坐标变换发送屏幕点击。'
                : observation ? (reasons[observation.image_error] || observation.image_error || '当前没有可用截图。') + ' 可使用返回的结构化元素。' : '';
            const select = get('nodes'), previous = selected;
            const nodes = observation?.nodes || [];
            if (changedObservation) {
                select.replaceChildren();
                for (const node of nodes) {
                    const option = doc.createElement('option');
                    option.value = node.node_ref;
                    option.textContent = [node.text || node.content_description || node.description || node.view_id || node.class_name || '元素',
                        node.clickable ? '可点击' : '', node.editable ? '可输入' : ''].filter(Boolean).join(' · ').slice(0, 220);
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
            model.select(target); get('title').textContent = target.name + ' · 手机控制';
            if (!dialog.open) dialog.showModal();
            run(() => model.status());
        }, model};
    }
    const exported = {Controller, screenPoint, create};
    if (typeof module === 'object' && module.exports) module.exports = exported;
    root.WeviarAndroidControl = exported;
})(globalThis);

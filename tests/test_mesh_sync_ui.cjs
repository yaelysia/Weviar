'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const source = fs.readFileSync('nodes.js', 'utf8');
const elements = new Map(), stamps = new Map();
function element(tag = 'div', textContent = '', className = '') {
    return {tag, textContent, className, children: [], value: '', hidden: false,
        append(...children) { this.children.push(...children); }};
}
const get = id => {
    if (!elements.has(id)) elements.set(id, element());
    return elements.get(id);
};
const text = node => node.textContent + node.children.map(text).join('');
const scope = {
    snapshot: {mesh: {domain: 'fixture', members: [
        {endpoint: 'local', name: '本机', local: true},
        {endpoint: 'peer-a', name: '设备甲', applied: true},
        {endpoint: 'peer-b', name: '设备乙', applied: true, platform:'android'}],
        project_sync: {'peer-a': {phase: 'error', error: '<未连接>', retry_seconds: 15},
            'peer-b': {phase: 'in_flight'}, local: {phase: 'error', error: '不能出现在本机'}}}},
    operation: null, devices: new Map(), $: get, create: element, findPeer: () => null,
    previewApplication: () => false, consoleIcon: name => element('svg','',name),
    small: value => element('small', value), button: name => element('button', name),
    show: (id, value) => { get(id).textContent = value; },
    updateList(id, value, render) {
        const stamp = JSON.stringify(value);
        if (stamps.get(id) !== stamp) { stamps.set(id, stamp); get(id).children = render(); }
    }
};
vm.createContext(scope);
vm.runInContext(source.slice(source.indexOf('function isPhone('),source.indexOf('function peerState(')),scope);
vm.runInContext(source.slice(source.indexOf('function memberProjectSync('),
    source.indexOf('function previewApplication(')), scope);
const rows = () => get('members').children[0].children.slice(1);
scope.renderMembers();
assert.equal(rows()[1].children[0].children[0].className,'computer');
assert.equal(rows()[2].children[0].children[0].className,'phone');
assert(!text(rows()[0]).includes('不能出现在本机'));
assert(text(rows()[1]).includes('项目同步失败 · <未连接> · 15 秒后重试'));
assert(text(rows()[2]).includes('项目同步中'));
assert(!text(rows()[2]).includes('<未连接>'));
assert(text(rows()[1]).includes('已就绪'), 'project synchronization must not revoke member authorization');
assert(text(rows()[1]).includes('查看设备') && text(rows()[1]).includes('退役'));

const oldRow = rows()[1];
scope.snapshot.mesh.project_sync['peer-a'] = {phase: 'applied', dirty: true, revision: 2};
scope.renderMembers();
assert.notEqual(rows()[1], oldRow, 'a sync-only change must invalidate the member rendering cache');
assert(text(rows()[1]).includes('项目待同步'));
assert(!text(rows()[1]).includes('项目已同步'));
scope.snapshot.mesh.project_sync['peer-a'].dirty = false;
scope.renderMembers();
assert(text(rows()[1]).includes('项目已同步'));
scope.snapshot.mesh.project_sync['peer-a'] = {phase: 'not_confirmed', error: '对端未返回摘要', retry_seconds: 0};
scope.renderMembers();
assert(text(rows()[1]).includes('项目同步尚未确认 · 对端未返回摘要'));
assert(!text(rows()[1]).includes('秒后重试'));
delete scope.snapshot.mesh.project_sync['peer-a'];
scope.renderMembers();
assert(!text(rows()[1]).includes('项目同步'), 'old peers without the field must not inherit stale sync state');
console.log('MESH_PROJECT_SYNC_MEMBER_STATUS_CHECK_OK');

'use strict';
// 成员列表：同步状态变化时要更新，但不能影响授权状态，也不能把本机或旧设备写成同步失败。
const assert = require('node:assert/strict');
const {panel, content: text} = require('./panel.cjs');
const {get, run, context} = panel();
const mesh = {
    domain: 'fixture', members: [
        {endpoint: 'local', name: '本机', local: true},
        {endpoint: 'peer-a', name: '设备甲', applied: true},
        {endpoint: 'peer-b', name: '设备乙', applied: false, platform: 'android'}],
    project_sync: {'peer-a': {phase: 'error', error: '<未连接>', retry_seconds: 15},
        'peer-b': {phase: 'in_flight'}, local: {phase: 'error', error: '不能出现在本机'}}
};
context.fixture = {local: {name: '本机'}, mesh, peers: []};
run('snapshot = fixture');
const rows = () => get('members').children;
const sync = value => { mesh.project_sync['peer-a'] = value; context.renderMembers(); return text(rows()[1]); };
context.renderMembers();
assert(!text(rows()[0]).includes('不能出现在本机'));
assert(text(rows()[1]).includes('项目同步失败：<未连接>，15 秒后重试'));
assert(!text(rows()[1]).includes('等待本机授权'), '同步失败不能撤销已有授权');
assert(text(rows()[2]).includes('Android 手机') && text(rows()[2]).includes('正在同步项目') && text(rows()[2]).includes('等待本机授权'));
assert(!text(rows()[2]).includes('<未连接>'));
assert(rows()[1].children[0].children[0].href.endsWith('/devices/peer-a'), '成员行要能打开设备页');

const oldRow = rows()[1];
assert(sync({phase: 'applied', dirty: true, revision: 2}).includes('项目等待同步'));
assert.notEqual(rows()[1], oldRow, '只有同步状态变化时也要重画成员行');
assert(!sync({phase: 'applied', dirty: false}).includes('项目'), '同步正常时不占版面');
const unconfirmed = sync({phase: 'not_confirmed', error: '对方未返回摘要', retry_seconds: 0});
assert(unconfirmed.includes('项目同步还没有确认：对方未返回摘要') && !unconfirmed.includes('秒后重试'));
assert(!sync(undefined).includes('项目'), '没有上报同步状态的旧设备不能沿用别的结果');
console.log('MESH_PROJECT_SYNC_MEMBER_STATUS_CHECK_OK');

'use strict';
// 云盘用量明细：两个云盘互不影响；刷新只改数字，不重建图表，不收起明细，也不动滚动位置。
const assert = require('node:assert/strict');
const {panel, content} = require('./panel.cjs');
const {context: scope} = panel();

function cloud(name, history) {
    return {name, policy: {zone: 'UTC', reset: '00:00', upload_day_limit: 1048576},
        usage: {upload: {today: 1048000, bytes: 8192, day_remaining: 576, speed: 12}, download: {today: 1024, bytes: 2048, speed: 8}}, history};
}
const first = cloud('first', [{date: '2026-12-10', upload: 8192, download: 2048}]), second = cloud('second', []);
const root = scope.cloudDetail(), other = scope.cloudDetail(), find = (node, name) => node.querySelector(name);
scope.updateCloudDetails(root, first);
scope.updateCloudDetails(other, second);
assert.equal(find(root, '.traffic-chart').children.length, 1);
assert.ok(content(find(root, '.cloud-limits')).includes('剩 576 B') && find(root, '.near'), '接近每日额度时要提醒');
assert.equal(find(root, '.history-empty').hidden, true);
assert.equal(find(other, '.traffic-chart').hidden, true);
assert.equal(find(other, '.history-disclosure').hidden, true);
assert.equal(find(other, '.history-empty').hidden, false);

const bar = find(root, '.traffic-chart').children[0], fold = find(root, '.history-disclosure'), scroll = find(root, '.history-scroll');
fold.open = true;
scroll.scrollTop = 123;
scope.updateCloudDetails(root, first);
assert.equal(find(root, '.traffic-chart').children[0], bar, '没有新数据时不重画图表');
first.history.push({date: '2026-12-11', upload: 100, download: 200});
scope.updateCloudDetails(root, first);
assert.equal(find(root, '.traffic-chart').children.length, 2);
assert.equal(fold.open, true);
assert.equal(scroll.scrollTop, 123);
assert.equal(find(other, '.traffic-chart').children.length, 0, '更新一个云盘不能改到另一个');
first.usage.upload.uncertain = true;
scope.updateCloudDetails(root, first);
assert.ok(content(find(root, '.cloud-note')).includes('估计值'));
console.log('CLOUD_DETAIL_ISOLATION_AND_REFRESH_CHECK_OK');

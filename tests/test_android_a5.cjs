const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const root = path.resolve(__dirname, '..');
const read = file => fs.readFileSync(path.join(root, file), 'utf8');

test('Android four-page navigation is shared by device, storage, exchange and settings', () => {
  const nav = read('android/app/src/main/java/org/weviar/android/AndroidNavigation.kt');
  for (const id of ['device', 'storage', 'exchange', 'settings']) assert.match(nav, new RegExp('"' + id + '"'));
  for (const page of ['MainActivity', 'StorageActivity', 'ExchangeActivity', 'SettingsActivity']) assert.ok(nav.includes(page + '::class.java'), page);
  assert.match(read('android/app/src/main/java/org/weviar/android/MainActivity.kt'), /AndroidNavigation\.setContent\(this, "device"/);
  assert.match(read('android/app/src/main/java/org/weviar/android/StorageActivity.kt'), /AndroidNavigation\.setContent\(this, "storage"/);
  assert.match(read('android/app/src/main/AndroidManifest.xml'), /\.ExchangeActivity/);
  assert.match(read('android/app/src/main/AndroidManifest.xml'), /\.SettingsActivity/);
});

const android = name => read('android/app/src/main/java/org/weviar/android/' + name + '.kt');

test('cold Android launches leave system bar styling until after content is installed', () => {
  assert.doesNotMatch(android('UiKit'), /window\.insetsController/);
  const nav = android('AndroidNavigation');
  const installed = nav.indexOf('activity.setContentView(root)');
  assert.ok(installed >= 0 && nav.indexOf('root.windowInsetsController') > installed);
});

test('storage keeps original executor, transfer IDs and incomplete states in its subpage', () => {
  const tasks = android('TransfersActivity');
  assert.match(android('StorageActivity'), /TransfersActivity::class/);
  for (const op of ['copy_query', 'copy_cancel', 'copy_resume']) assert.ok(tasks.includes(op), op);
  assert.match(tasks, /已受理，尚未确认/);
  assert.match(tasks, /transferPhase\(record\)/);
  assert.match(tasks, /"missing" -> "原执行端未找到该任务，未重新提交。"/);
  assert.match(android('StorageEvent'), /optBoolean\("found", true\) == false -> "missing"/);
  assert.match(tasks, /"cancelled", "error"/);
  assert.match(tasks, /optJSONObject\("executor"\)\?\.optJSONObject\("member"\)/);
  assert.match(tasks, /结果未知/);
});

test('exchange UI takes typed messages and delegates system and service operations', () => {
  const ui = android('ExchangeActivity');
  assert.doesNotMatch(ui, /JSONObject|JSONArray|StorageStore|CoreService|contentResolver|content_send/);
  assert.doesNotMatch(android('StorageActivity'), /ACTION_SEND|content_import/);
  const api = android('ExchangeRepository');
  for (const op of ['content.mark_read', 'content_import', 'content_send', 'content_receipt', 'content_fetch']) assert.ok(api.includes(op), op);
  const system = android('ExchangeSystem');
  for (const op of ['ACTION_OPEN_DOCUMENT','ACTION_SEND_MULTIPLE','ACTION_IMAGE_CAPTURE','ACTION_CREATE_DOCUMENT','ACTION_VIEW','createChooser']) assert.ok(system.includes(op), op);
  assert.match(system, /"image\/\*", "video\/\*"/);
  assert.match(system, /"audio\/\*"/);
  assert.doesNotMatch(system, /Uri\.fromFile|file:\/\//);
  const manifest = read('android/app/src/main/AndroidManifest.xml');
  assert.match(manifest, /ExchangeActivity" android:exported="true"[^>]*>\s*<intent-filter>\s*<action android:name="android.intent.action.SEND"/);
  assert.match(manifest, /ExchangeProvider"[^>]*android:exported="false"[^>]*android:grantUriPermissions="true"/);
});

test('Android Skill documents the authenticated observe-act-receipt-close flow', () => {
  const skill = read('skills/weviar/references/android.md');
  for (const op of ['android.control.status', 'android.control.open', 'android.screen.inspect', 'android.input.execute', 'android.input.receipt', 'android.control.close']) assert.ok(skill.includes(op), op);
  assert.ok(skill.includes('不重新执行动作'));
  assert.ok(skill.includes('copy_files'));
  assert.ok(read('skills/weviar/SKILL.md').includes('](references/android.md)'));
  assert.ok(skill.includes('<!-- Managed by Claude Workbench -->'), 'installer requires managed reference files');
  const catalog = JSON.parse(read('terminal-prototype/src/capabilities/m1.json'));
  const documented = [...skill.matchAll(/`(content\.[\w.]+)`/g)].map(match => match[1]);
  for (const id of ['content.item.send','content.item.receipt','content.inbox.list','content.item.mark_read']) assert.ok(documented.includes(id), id);
  for (const id of documented) assert.ok(catalog.some(item => item.id === id), id);
  assert.ok(skill.includes('original_request_id'));
});

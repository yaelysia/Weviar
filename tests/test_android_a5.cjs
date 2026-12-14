const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const root = path.resolve(__dirname, '..');
const read = file => fs.readFileSync(path.join(root, file), 'utf8');

test('Android four-page navigation is shared by device, storage, tasks and settings', () => {
  const nav = read('android/app/src/main/java/org/weviar/android/AndroidNavigation.kt');
  for (const id of ['device', 'storage', 'tasks', 'settings']) assert.match(nav, new RegExp('"' + id + '"'));
  for (const page of ['MainActivity', 'StorageActivity', 'TasksActivity', 'SettingsActivity']) assert.ok(nav.includes(page + '::class.java'), page);
  assert.match(read('android/app/src/main/java/org/weviar/android/MainActivity.kt'), /AndroidNavigation\.setContent\(this, "device"/);
  assert.match(read('android/app/src/main/java/org/weviar/android/StorageActivity.kt'), /AndroidNavigation\.setContent\(this, "storage"/);
  assert.match(read('android/app/src/main/AndroidManifest.xml'), /\.TasksActivity/);
  assert.match(read('android/app/src/main/AndroidManifest.xml'), /\.SettingsActivity/);
});

test('task UI queries the original executor and never treats acceptance as completion', () => {
  const tasks = read('android/app/src/main/java/org/weviar/android/TasksActivity.kt');
  for (const op of ['copy_query', 'copy_cancel', 'copy_resume', 'content.mark_read', 'content_send', 'content_receipt']) assert.ok(tasks.includes(op), op);
  assert.match(tasks, /已受理，待查询/);
  assert.match(tasks, /optBoolean\("found", true\) == false -> "missing"/);
  assert.match(tasks, /"cancelled", "error"/);
  assert.match(tasks, /getJSONObject\("executor"\)\.getJSONObject\("member"\)/);
  assert.match(tasks, /结果未知/);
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

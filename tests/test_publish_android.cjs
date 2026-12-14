'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const {createHash} = require('node:crypto');
const publish = require('../tools/publish-node-release.cjs');

test('only the pinned APK survives a draft retry, before any tag or asset mutation', async t => {
  const hash = 'a'.repeat(64);
  const apk = {id: 1, name: 'weviar-android-1.0.0-arm64-v8a.apk', size: 10, digest: 'sha256:' + hash, state: 'uploaded'};
  const draft = {id: 2, tag_name: 'v1.0.0', target_commitish: 'commit', draft: true};
  t.mock.method(fs, 'readdirSync', () => ['SHA256SUMS']);
  t.mock.method(fs, 'readFileSync', path => path === 'wevia-release.json'
    ? JSON.stringify({version: '1.0.0', android_sha256: hash}) : 'fixture');
  const changes = [];
  const repos = {
    listReleases() {}, listReleaseAssets() {},
    deleteReleaseAsset: async args => changes.push(args.asset_id),
    uploadReleaseAsset: async ({data}) => ({data: {state: 'uploaded', size: data.length,
      digest: 'sha256:' + createHash('sha256').update(data).digest('hex')}}),
    updateRelease: async args => { changes.push(args.draft); return {data: {}}; },
  };
  const git = {getRef: async () => { throw {status: 404}; }, createRef: async () => changes.push('tag')};
  const run = assets => publish({context: {repo: {}, sha: 'commit'}, core: {notice() {}},
    github: {rest: {git, repos}, paginate: async method => method === repos.listReleases ? [draft] : assets}});
  await assert.rejects(run([]), /verified product APK/);
  await assert.rejects(run([{...apk, digest: 'sha256:' + 'b'.repeat(64)}]), /verified product APK/);
  assert.deepEqual(changes, []);
  await run([apk, {id: 3, name: 'SHA256SUMS'}]);
  assert.deepEqual(changes, ['tag', 3, false]);
});

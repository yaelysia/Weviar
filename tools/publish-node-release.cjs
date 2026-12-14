'use strict';

module.exports = async ({github, context, core}) => {
  const fs = require('node:fs');
  const path = require('node:path');
  const crypto = require('node:crypto');
  const {owner, repo} = context.repo;
  const manifest = JSON.parse(fs.readFileSync('wevia-release.json', 'utf8'));
  const tag = 'v' + manifest.version;
  const folder = path.join('output/publish', manifest.version);
  const alpha = manifest.version.includes('-alpha.');
  const files = fs.readdirSync(folder).sort();
  const notes = fs.readFileSync(`docs/releases/${manifest.version}.md`, 'utf8');
  let tagObject;
  try {
    tagObject = (await github.rest.git.getRef({owner, repo, ref: 'tags/' + tag})).data.object;
  } catch (error) {
    if (error.status !== 404) throw error;
  }
  if (tagObject && (tagObject.type !== 'commit' || tagObject.sha !== context.sha)) {
    throw new Error(`${tag} already points to another commit; refusing to move it.`);
  }
  const releases = await github.paginate(github.rest.repos.listReleases, {owner, repo, per_page: 100});
  let release = releases.find(item => item.tag_name === tag);
  if (release && !release.draft) {
    if (!tagObject) throw new Error(`${tag} is published without the expected commit tag.`);
    core.notice(`${tag} is already published; no assets were changed.`);
    return;
  }
  if (release && release.target_commitish !== context.sha) {
    throw new Error(`${tag} has a draft for another commit; refusing to replace it.`);
  }
  // The product signer stays offline. Only accept its pinned APK from this commit's draft.
  const apk = `weviar-android-${manifest.version}-arm64-v8a.apk`;
  const previous = release ? await github.paginate(github.rest.repos.listReleaseAssets,
    {owner, repo, release_id: release.id, per_page: 100}) : [];
  let uploads = previous;
  if (Object.hasOwn(manifest, 'android_sha256')) {
    const matches = previous.filter(asset => asset.name === apk);
    const hash = manifest.android_sha256;
    if (typeof hash !== 'string' || !/^[a-f0-9]{64}$/.test(hash) || matches.length !== 1 ||
        matches[0].state !== 'uploaded' || !(matches[0].size > 0) || matches[0].digest !== 'sha256:' + hash) {
      throw new Error(`${apk}: stage the verified product APK in this commit's draft before publishing.`);
    }
    uploads = previous.filter(asset => asset.name !== apk);
  }
  if (uploads.some(asset => !files.includes(asset.name))) {
    throw new Error(`${tag} contains unexpected draft assets; refusing to replace them.`);
  }
  if (!tagObject) {
    await github.rest.git.createRef({owner, repo, ref: 'refs/tags/' + tag, sha: context.sha});
  }
  if (!release) {
    release = (await github.rest.repos.createRelease({owner, repo, tag_name: tag,
      target_commitish: context.sha, name: 'Weviar ' + tag, body: notes, draft: true, prerelease: alpha})).data;
  }
  // Only this commit's unpublished draft may be resumed after an interrupted upload.
  for (const asset of uploads) {
    await github.rest.repos.deleteReleaseAsset({owner, repo, asset_id: asset.id});
  }
  for (const name of files) {
    const data = fs.readFileSync(path.join(folder, name));
    const asset = (await github.rest.repos.uploadReleaseAsset({owner, repo, release_id: release.id,
      name, data, headers: {'content-type': name.endsWith('.zip') ? 'application/zip' : 'text/plain'}})).data;
    const digest = 'sha256:' + crypto.createHash('sha256').update(data).digest('hex');
    if (asset.size !== data.length || asset.digest !== digest || asset.state !== 'uploaded') {
      throw new Error(`${name}: GitHub did not confirm the uploaded size and SHA-256.`);
    }
  }
  const published = (await github.rest.repos.updateRelease({owner, repo, release_id: release.id,
    body: notes, draft: false, prerelease: alpha, make_latest: alpha ? 'false' : 'legacy'})).data;
  core.notice(`Published ${published.html_url} from ${context.sha}.`);
};

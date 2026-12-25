'use strict';
// Invoked only by the authorized release workflow after both platform builds.
// API adapter is injected; tests never contact GitHub or inspect credentials.
const fs = require('node:fs/promises');
const path = require('node:path');
const crypto = require('node:crypto');
const { namesFor, digest, validateFeed, validateMacManifest, validateWindowsManifest } = require('./prepare-release-assets');
const { compareVersions } = require('./lib/update-manifest');
function parsePositiveAttempt(value) {
  if (typeof value !== 'string' && typeof value !== 'number') return null;
  const text = String(value);
  return /^[1-9]\d*$/.test(text) ? text : null;
}
function expectedAttemptFor(platform, currentAttempt, platformRunAttempts) {
  if (platformRunAttempts === undefined) return currentAttempt;
  if (!platformRunAttempts || typeof platformRunAttempts !== 'object' || Array.isArray(platformRunAttempts) || !Object.hasOwn(platformRunAttempts, platform)) {
    throw Error('Unpaired release provenance.');
  }
  const expected = parsePositiveAttempt(platformRunAttempts[platform]);
  if (!expected || BigInt(expected) > BigInt(currentAttempt)) {
    throw Error('Unpaired release provenance.');
  }
  return expected;
}
async function verifyInputs({ artifactDirectory, version, sha, runId, runAttempt, platformRunAttempts, publicKey }) {
  if (!publicKey || crypto.createPublicKey(publicKey).asymmetricKeyType !== 'ed25519') throw Error('Approved release public key required.');
  const currentRunId = String(runId ?? '');
  const currentAttempt = parsePositiveAttempt(runAttempt);
  if (!/^\d+$/.test(currentRunId) || !currentAttempt) throw Error('Unpaired release provenance.');
  const assets = [];
  for (const platform of ['windows', 'macos']) {
    const expectedAttempt = expectedAttemptFor(platform, currentAttempt, platformRunAttempts);
    const directory = path.join(artifactDirectory, `release-${platform}`);
    const name = `release-provenance-${platform}.json`;
    const bytes = await fs.readFile(path.join(directory, name));
    if (bytes.length > 16384) throw Error('Oversized provenance.');
    const provenance = JSON.parse(bytes);
    const expected = namesFor(platform, version);
    if (provenance.schemaVersion !== 1 || provenance.platform !== platform || provenance.version !== version ||
        provenance.commit !== sha || provenance.runId !== currentRunId || provenance.runAttempt !== expectedAttempt ||
        !Array.isArray(provenance.files) || provenance.files.length !== expected.length ||
        provenance.files.map(file => file.name).sort().join() !== expected.slice().sort().join()) throw Error('Unpaired release provenance.');
    if ((await fs.readdir(directory)).sort().join() !== [...expected, name].sort().join()) throw Error('Unexpected staged release file.');
    for (const file of provenance.files) {
      const fullPath = path.join(directory, file.name);
      if (!(await fs.lstat(fullPath)).isFile()) throw Error('Release asset cannot be a symlink.');
      const actual = await digest(fullPath);
      if (actual.size !== file.size || actual.hash !== file.sha256) throw Error('Release asset changed after staging.');
      assets.push({ name: file.name, path: fullPath, ...actual });
    }
    await validateFeed(directory, platform, version);
    if (platform === 'macos') await validateMacManifest(directory, version, publicKey);
    if (platform === 'windows') await validateWindowsManifest(directory, version, publicKey);
    assets.push({ name, path: path.join(directory, name), ...(await digest(path.join(directory, name))) });
  }
  return assets;
}
const DEFAULT_UPLOAD_RETRY_DELAYS_MS = [1000, 3000];
const TRANSIENT_UPLOAD_ERROR_CODES = new Set([
  'ECONNRESET',
  'ETIMEDOUT',
  'EPIPE',
  'EAI_AGAIN',
  'ENETUNREACH',
  'ECONNABORTED',
  'UND_ERR_SOCKET',
  'UND_ERR_CONNECT_TIMEOUT',
  'UND_ERR_HEADERS_TIMEOUT',
  'UND_ERR_BODY_TIMEOUT',
]);
function isTransientUploadError(error) {
  const status = error && (error.status ?? error.response?.status);
  if (status !== undefined && status !== null) {
    const code = Number(status);
    return code >= 500 && code <= 599;
  }
  const errCode = error && (error.code ?? error.cause?.code);
  return typeof errCode === 'string' && TRANSIENT_UPLOAD_ERROR_CODES.has(errCode);
}
async function uploadAssetWithRetry(call, { delaysMs = DEFAULT_UPLOAD_RETRY_DELAYS_MS, sleep = ms => new Promise(resolve => setTimeout(resolve, ms)) } = {}) {
  for (let attempt = 0; ; attempt += 1) {
    try {
      return await call();
    } catch (error) {
      if (attempt >= delaysMs.length || !isTransientUploadError(error)) throw error;
      await sleep(delaysMs[attempt]);
    }
  }
}
async function maybe(call) { try { return (await call()).data; } catch (error) { if (error.status === 404) return null; throw error; } }
async function publishRelease({ github, context, artifactDirectory = 'staging',
  version = require('../package.json').version, publicKey = require('./lib/update-trust').publicKey,
  runId = process.env.GITHUB_RUN_ID, runAttempt = process.env.GITHUB_RUN_ATTEMPT, platformRunAttempts,
  uploadRetryDelaysMs = DEFAULT_UPLOAD_RETRY_DELAYS_MS, sleep }) {
  const { owner, repo } = context.repo;
  if (owner !== 'Coke1120' || repo !== 'Morrow-Mail' || !/^[a-f0-9]{40}$/.test(context.sha || '') ||
      !['push', 'workflow_dispatch'].includes(context.eventName) ||
      (context.eventName === 'push' ? context.ref !== `refs/tags/v${version}` : context.ref !== 'refs/heads/main')) throw Error('Release context rejected.');
  const assets = await verifyInputs({ artifactDirectory, version, sha: context.sha, publicKey, runId, runAttempt, platformRunAttempts });
  const tag = `v${version}`;
  const releaseName = version === '0.4.0' ? 'v0.4' : version;
  const existing = await maybe(() => github.rest.repos.getReleaseByTag({ owner, repo, tag }));
  if (existing) throw Error('Release already exists; existing assets will not be replaced.');
  const latest = await maybe(() => github.rest.repos.getLatestRelease({ owner, repo }));
  if (latest && (!/^v\d+\.\d+\.\d+$/.test(latest.tag_name) || compareVersions(version, latest.tag_name.slice(1)) <= 0)) throw Error('Release downgrade or replay rejected.');
  const ref = await maybe(() => github.rest.git.getRef({ owner, repo, ref: `tags/${tag}` }));
  if (ref) {
    let object = ref.object;
    if (object.type === 'tag') object = (await github.rest.git.getTag({ owner, repo, tag_sha: object.sha })).data.object;
    if (object.type !== 'commit' || object.sha !== context.sha) throw Error('Release tag points to a different source commit.');
  }
  const notes = await github.rest.repos.generateReleaseNotes({ owner, repo, tag_name: tag, target_commitish: context.sha });
  const appNotes = require('../shared/changelog').notesFor(version).map(line => `- ${line}`).join('\n');
  const details = await fs.readFile(path.join(__dirname, '..', 'docs', 'releases', `v${version}.md`), 'utf8')
    .catch(error => { if (error.code === 'ENOENT') return ''; throw error; });
  const body = `${notes.data.body}${appNotes ? `\n\n## App changes\n${appNotes}` : ''}${details ? `\n\n${details.trim()}` : ''}\n\nmacOS update migration: Electron 0.2.4/0.2.5 requires one manual bridge installation. This macOS release is ad hoc signed and is not Apple Developer ID signed or notarized. Ed25519 authenticates the release download; it does not grant macOS execution permission or promise unattended installation. The updater checks policy on the destination Mac and, when approval or permissions are needed, offers a verified download for manual installation through Finder and macOS prompts. Automated replacement, when permitted, retains a recovery backup. Windows remains unsigned. See docs/SIGNED_UPDATES.md at this release tag for installation and recovery limits.\n\nValidation limits: Native macOS/Windows updater end-to-end transitions and real Microsoft personal/work-account authorization remain unverified. Microsoft onboarding still uses separate resource-specific authorization steps; combined one-step consent is not implemented. OS overlay and always-show scrollbar preferences still need native smoke checks.\n\nSource: ${context.sha}\n`;
  const release = (await github.rest.repos.createRelease({ owner, repo, tag_name: tag, target_commitish: context.sha, name: releaseName, body, draft: true, prerelease: false, make_latest: 'false' })).data;
  // Any failure from here preserves a private draft; never delete or overwrite
  // existing assets, and never promote an incompletely verified release.
  const uploaded = [];
  for (const asset of assets) {
    const data = await fs.readFile(asset.path);
    if (data.length !== asset.size || crypto.createHash('sha256').update(data).digest('hex') !== asset.hash) throw Error('Release asset changed before upload.');
    const remote = (await uploadAssetWithRetry(
      () => github.rest.repos.uploadReleaseAsset({ owner, repo, release_id: release.id, name: asset.name, data, headers: { 'content-type': 'application/octet-stream', 'content-length': data.length } }),
      { delaysMs: uploadRetryDelaysMs, ...(sleep ? { sleep } : {}) },
    )).data;
    if (remote.name !== asset.name || remote.size !== asset.size) throw Error('Uploaded asset metadata mismatch.');
    uploaded.push({ ...asset, id: remote.id });
  }
  const listed = await github.paginate(github.rest.repos.listReleaseAssets, { owner, repo, release_id: release.id, per_page: 100 });
  if (listed.map(item => item.name).sort().join() !== assets.map(item => item.name).sort().join()) throw Error('Draft asset set mismatch.');
  for (const asset of uploaded) {
    const response = await github.rest.repos.getReleaseAsset({ owner, repo, asset_id: asset.id, headers: { accept: 'application/octet-stream' } });
    if (!(Buffer.isBuffer(response.data) || response.data instanceof ArrayBuffer || ArrayBuffer.isView(response.data))) throw Error('Downloaded release asset was not binary.');
    const bytes = Buffer.from(response.data);
    if (bytes.length !== asset.size || crypto.createHash('sha256').update(bytes).digest('hex') !== asset.hash) throw Error('Published bytes do not match staged assets.');
  }
  const final = (await github.rest.repos.updateRelease({ owner, repo, release_id: release.id, draft: false, prerelease: false, make_latest: 'true' })).data;
  if (final.draft || final.prerelease || final.tag_name !== tag) throw Error('Release promotion response was unexpected.');
  return final.html_url;
}
module.exports = publishRelease;
module.exports.verifyInputs = verifyInputs;
module.exports.isTransientUploadError = isTransientUploadError;
module.exports.uploadAssetWithRetry = uploadAssetWithRetry;

'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');
const { prepare, namesFor } = require('./prepare-release-assets');
const { artifactURL, macZipName } = require('./lib/update-manifest');
const { createManifest } = require('./create-update-manifest');
const publish = require('./publish-release');
const version = require('../package.json').version, sha = 'a'.repeat(40), runId = '123', runAttempt = '1';
const missing = () => { const e = Error('not found'); e.status = 404; throw e; };
function mock({ failUpload = false, uploadErrors = [], corruptDownload = false, existing = false, wrongTag = false } = {}) {
  const calls = [], assets = new Map(), queuedErrors = uploadErrors.slice();
  const repos = {
    getReleaseByTag: async () => existing ? { data: { id: 9 } } : missing(),
    getLatestRelease: async () => ({ data: { tag_name: 'v0.2.5' } }),
    generateReleaseNotes: async () => ({ data: { body: 'Fixture release notes' } }),
    createRelease: async args => { calls.push(['create', args]); return { data: { id: 1 } }; },
    uploadReleaseAsset: async args => {
      calls.push(['upload', args.name]);
      if (queuedErrors.length > 0) {
        const next = queuedErrors.shift();
        if (next) throw next;
      }
      if (failUpload) throw Error('fixture upload failed');
      const id = assets.size + 1; assets.set(id, { name: args.name, data: Buffer.from(args.data) });
      return { data: { id, name: args.name, size: args.data.length } };
    },
    listReleaseAssets() {},
    getReleaseAsset: async args => ({ data: corruptDownload ? Buffer.from('tampered') : assets.get(args.asset_id)?.data }),
    updateRelease: async args => { calls.push(['promote', args]); return { data: { draft: false, prerelease: false, tag_name: `v${version}`, html_url: `https://github.com/Coke1120/Morrow-Mail/releases/tag/v${version}` } }; },
  };
  return { calls, rest: { repos, git: { getRef: async () => ({ data: { object: { type: 'commit', sha: wrongTag ? 'b'.repeat(40) : sha } } }) } },
    paginate: async () => Array.from(assets.entries()).map(([id, item]) => ({ id, name: item.name })) };
}

(async () => {
  const pkg = require('../package.json');
  assert.deepEqual(namesFor('windows', version), [
    'Morrow-Mail-Setup.exe',
    'Morrow-Mail-Setup.exe.blockmap',
    'Morrow-Mail.exe',
    'latest.yml',
    'update-manifest-windows-x64.json',
    'update-manifest-windows-x64.json.sig',
  ]);
  assert.equal(namesFor('macos', version)[0], macZipName('arm64'));
  assert.equal(namesFor('macos', version)[1], `${macZipName('arm64')}.blockmap`);
  assert.equal(Object.hasOwn(pkg, 'build'), false);
  assert.equal(artifactURL(version, 'arm64'), `https://github.com/Coke1120/Morrow-Mail/releases/download/v${version}/${macZipName('arm64')}`);
  for (const name of [...namesFor('windows', version), ...namesFor('macos', version)]) assert.equal(name.includes(version), false, name);
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'morrow-release-test-'));
  try {
    const keys = crypto.generateKeyPairSync('ed25519');
    const publicKey = keys.publicKey.export({ format: 'pem', type: 'spki' });
    const privateKey = keys.privateKey.export({ format: 'pem', type: 'pkcs8' });
    const staging = path.join(root, 'staging'); await fs.mkdir(staging);
    for (const platform of ['windows', 'macos']) {
      const dist = path.join(root, platform); await fs.mkdir(dist);
      const names = namesFor(platform, version), bytes = Buffer.from('fixture ' + platform);
      for (const name of names.filter(n => /\.(exe|zip|blockmap)$/.test(n))) await fs.writeFile(path.join(dist, name), bytes);
      const hash = crypto.createHash('sha512').update(bytes).digest('base64');
      await fs.writeFile(path.join(dist, platform === 'windows' ? 'latest.yml' : 'latest-mac.yml'), JSON.stringify({ version, path: names[0], sha512: hash, files: [{ url: names[0], size: bytes.length, sha512: hash }] }));
      await createManifest({
        artifact: path.join(dist, names[0]),
        version,
        privateKey,
        publicKey,
        outputDir: path.join(dist, 'signed-update-manifest'),
        platform: platform === 'windows' ? 'win32' : 'darwin',
        arch: platform === 'windows' ? 'x64' : 'arm64',
      });
      await prepare({ platform, version, commit: sha, runId, runAttempt, dist, output: path.join(staging, `release-${platform}`), publicKey });
    }
    const args = { context: { repo: { owner: 'Coke1120', repo: 'Morrow-Mail' }, sha, eventName: 'push', ref: `refs/tags/v${version}` }, artifactDirectory: staging, version, publicKey, runId, runAttempt };
    const good = mock(); await publish({ ...args, github: good });
    assert.equal(good.calls[0][1].tag_name, `v${version}`, 'release tag retains the full package Semver');
    assert.equal(good.calls[0][1].name, version === '0.4.0' ? 'v0.4' : version, 'v0.4 display name is separate from its v0.4.0 tag');
    assert.match(good.calls[0][1].body, /Fixture release notes/);
    for (const line of require('../shared/changelog').notesFor(version)) assert.ok(good.calls[0][1].body.includes(line));
    const details = await fs.readFile(path.join(__dirname, '..', 'docs', 'releases', `v${version}.md`), 'utf8')
      .catch(error => { if (error.code === 'ENOENT') return ''; throw error; });
    if (details) assert.ok(good.calls[0][1].body.includes(details.trim()), 'versioned rollout notes reach the published body');
    assert.match(good.calls[0][1].body, /not Apple Developer ID signed or notarized/);
    assert.match(good.calls[0][1].body, /manual installation through Finder/);
    assert.equal(good.calls[0][0], 'create'); assert.equal(good.calls[0][1].draft, true);
    assert.equal(good.calls.at(-1)[0], 'promote'); assert.equal(good.calls.at(-1)[1].make_latest, 'true');
    assert.equal(good.calls.filter(c => c[0] === 'upload').length, 13);
    for (const issue of [{ failUpload: true }, { corruptDownload: true }]) {
      const api = mock(issue); await assert.rejects(publish({ ...args, github: api }));
      assert.ok(api.calls.some(c => c[0] === 'create')); assert.ok(!api.calls.some(c => c[0] === 'promote'));
    }
    {
      const delays = [];
      const err500 = Object.assign(Error('upstream 500'), { status: 500 });
      const transient500 = mock({ uploadErrors: [err500] });
      await publish({ ...args, github: transient500, uploadRetryDelaysMs: [10, 20], sleep: async ms => { delays.push(ms); } });
      assert.deepEqual(delays, [10]);
      assert.equal(transient500.calls.filter(c => c[0] === 'upload').length, 14);
      assert.equal(transient500.calls.at(-1)[0], 'promote');

      const netDelays = [];
      const netErr = Object.assign(Error('socket hang up'), { code: 'ECONNRESET' });
      const transientNet = mock({ uploadErrors: [netErr] });
      await publish({ ...args, github: transientNet, uploadRetryDelaysMs: [10, 20], sleep: async ms => { netDelays.push(ms); } });
      assert.deepEqual(netDelays, [10]);
      assert.equal(transientNet.calls.filter(c => c[0] === 'upload').length, 14);
      assert.equal(transientNet.calls.at(-1)[0], 'promote');

      for (const status of [403, 422]) {
        const clientDelays = [];
        const err4xx = Object.assign(Error(`http ${status}`), { status });
        const nonRetryable = mock({ uploadErrors: [err4xx] });
        await assert.rejects(publish({ ...args, github: nonRetryable, uploadRetryDelaysMs: [10, 20], sleep: async ms => { clientDelays.push(ms); } }));
        assert.deepEqual(clientDelays, [], `HTTP ${status} must not retry`);
        assert.equal(nonRetryable.calls.filter(c => c[0] === 'upload').length, 1, `HTTP ${status} must fail on first upload attempt`);
        assert.ok(!nonRetryable.calls.some(c => c[0] === 'promote'));
      }

      const exhaustedDelays = [];
      const err503 = Object.assign(Error('service unavailable'), { status: 503 });
      const exhausted = mock({ uploadErrors: [err503, err503, err503] });
      await assert.rejects(publish({ ...args, github: exhausted, uploadRetryDelaysMs: [10, 20], sleep: async ms => { exhaustedDelays.push(ms); } }));
      assert.deepEqual(exhaustedDelays, [10, 20]);
      assert.equal(exhausted.calls.filter(c => c[0] === 'upload').length, 3);
      assert.ok(!exhausted.calls.some(c => c[0] === 'promote'));
    }
    for (const issue of [{ existing: true }, { wrongTag: true }]) {
      const api = mock(issue); await assert.rejects(publish({ ...args, github: api })); assert.equal(api.calls.length, 0);
    }
    const nextAttempt = '2';
    const wrongAttempt = mock();
    await assert.rejects(publish({ ...args, runAttempt: nextAttempt, github: wrongAttempt }), /provenance/);
    assert.equal(wrongAttempt.calls.length, 0);

    for (const platform of ['windows', 'macos']) {
      const directory = path.join(staging, `release-${platform}`);
      const provenanceFile = path.join(directory, `release-provenance-${platform}.json`);
      const omitted = path.join(root, `omitted-${platform}`);
      await fs.rename(directory, omitted);
      const onePlatform = mock();
      await assert.rejects(publish({ ...args, github: onePlatform }), {
        code: 'ENOENT', path: provenanceFile,
      });
      assert.equal(onePlatform.calls.length, 0, `missing ${platform} must block release writes`);
      await fs.rename(omitted, directory);

      const originalProvenance = await fs.readFile(provenanceFile, 'utf8');
      const provenance = { ...JSON.parse(originalProvenance), runAttempt: nextAttempt };
      await fs.writeFile(provenanceFile, JSON.stringify(provenance));
      const mixedAttempts = mock();
      await assert.rejects(publish({ ...args, runAttempt: nextAttempt, github: mixedAttempts }), /provenance/);
      assert.equal(mixedAttempts.calls.length, 0, `mixing ${platform} with a previous attempt must block release writes`);

      // Re-run failed jobs: only the failed job re-runs on attempt 2, while the
      // previously succeeded job preserves its attempt 1 artifact and provenance.
      const otherPlatform = platform === 'windows' ? 'macos' : 'windows';
      const platformRunAttempts = { [platform]: nextAttempt, [otherPlatform]: runAttempt };
      const rerunSuccess = mock();
      await publish({ ...args, runAttempt: nextAttempt, platformRunAttempts, github: rerunSuccess });
      assert.equal(rerunSuccess.calls.at(-1)[0], 'promote', `re-running failed ${platform} job succeeds when upstream job outputs bind each platform attempt`);

      const wrongUpstreamAttempt = mock();
      await assert.rejects(publish({
        ...args,
        runAttempt: nextAttempt,
        platformRunAttempts: { windows: nextAttempt, macos: nextAttempt },
        github: wrongUpstreamAttempt,
      }), /provenance/);
      assert.equal(wrongUpstreamAttempt.calls.length, 0, 'mismatched upstream job attempt must reject stale artifact provenance');

      const futureAttempt = mock();
      await assert.rejects(publish({
        ...args,
        runAttempt: nextAttempt,
        platformRunAttempts: { ...platformRunAttempts, [otherPlatform]: '3' },
        github: futureAttempt,
      }), /provenance/);
      assert.equal(futureAttempt.calls.length, 0, 'upstream attempt newer than publish attempt must be rejected');

      for (const badAttempts of [
        {},
        { [platform]: nextAttempt },
        { ...platformRunAttempts, [otherPlatform]: '' },
        { ...platformRunAttempts, [otherPlatform]: '0' },
      ]) {
        const invalidUpstream = mock();
        await assert.rejects(publish({
          ...args,
          runAttempt: nextAttempt,
          platformRunAttempts: badAttempts,
          github: invalidUpstream,
        }), /provenance/);
        assert.equal(invalidUpstream.calls.length, 0);
      }

      const crossRunProvenance = { ...JSON.parse(originalProvenance), runAttempt: nextAttempt, runId: '999' };
      await fs.writeFile(provenanceFile, JSON.stringify(crossRunProvenance));
      const crossRun = mock();
      await assert.rejects(publish({ ...args, runAttempt: nextAttempt, platformRunAttempts, github: crossRun }), /provenance/);
      assert.equal(crossRun.calls.length, 0, 'cross-run provenance must remain rejected on partial reruns');

      await fs.writeFile(provenanceFile, originalProvenance);
    }

    const noKey = mock(); await assert.rejects(publish({ ...args, publicKey: '', github: noKey }), /public key/); assert.equal(noKey.calls.length, 0);
    const wrongRef = mock(); await assert.rejects(publish({ ...args, context: { ...args.context, ref: 'refs/heads/feature' }, github: wrongRef }), /context/);
    const file = path.join(staging, 'release-macos', namesFor('macos', version)[0]); await fs.appendFile(file, 'tamper');
    const changed = mock(); await assert.rejects(publish({ ...args, github: changed }), /changed/); assert.equal(changed.calls.length, 0);
    const again = path.join(root, 'again');
    await fs.appendFile(path.join(root, 'windows', namesFor('windows', version)[0]), 'tamper');
    await assert.rejects(prepare({ platform: 'windows', version, commit: sha, runId, runAttempt, dist: path.join(root, 'windows'), output: again, publicKey }), /feed/);
    console.log('Paired release staging and draft-only publication failure tests passed (mock API; no network).');
  } finally { await fs.rm(root, { recursive: true, force: true }); }
})().catch(error => { console.error(error); process.exitCode = 1; });

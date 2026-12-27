'use strict';
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const yaml = require('js-yaml');
const { preflight } = require('./release-preflight');
const { signRelease } = require('./sign-release-manifest');
const { verifyReleaseMacos } = require('./verify-release-macos');
const { assessBundleTrust } = require('./lib/update-installer');
const { verifyManifest } = require('./lib/update-manifest');

(async () => {
  const pair = crypto.generateKeyPairSync('ed25519');
  const publicKey = pair.publicKey.export({ type: 'spki', format: 'pem' });
  const privateKey = pair.privateKey.export({ type: 'pkcs8', format: 'pem' });
  const legacyPublicKey = require('./lib/update-trust').publicKey;
  const legacyKey = crypto.createPublicKey(legacyPublicKey);
  assert.equal(legacyKey.asymmetricKeyType, 'ed25519');
  assert.equal(legacyKey.export({ type: 'spki', format: 'pem' }), legacyPublicKey);
  assert.equal(crypto.createHash('sha256').update(legacyKey.export({ type: 'spki', format: 'der' })).digest('hex'),
    '3acce483f67ca8e9baf5430da27630f7dca1daa7d7344d16e014619a8a15f918');
  const base = { publicKey, signingKeyPresent: true, version: '0.2.6', ref: 'refs/heads/main', sha: 'a'.repeat(40) };
  assert.equal(preflight(base).version, '0.2.6');
  assert.equal(preflight({ ...base, publicKey: legacyPublicKey }).publicKeyFingerprint,
    '3acce483f67ca8e9baf5430da27630f7dca1daa7d7344d16e014619a8a15f918');
  assert.throws(() => preflight({ ...base, publicKey: legacyPublicKey, signingKeyPresent: false }), /secret/);
  assert.equal(preflight({ ...base, ref: 'refs/tags/v0.2.6' }).sha, base.sha);
  assert.match(preflight(base).publicKeyFingerprint, /^[a-f0-9]{64}$/);
  for (const [field, value] of [
    ['publicKey', ''], ['publicKey', 'malformed'], ['publicKey', privateKey],
    ['signingKeyPresent', false], ['signingKeyPresent', 'true'],
    ['ref', 'refs/heads/feature'], ['ref', 'refs/tags/v0.2.5'],
    ['version', '0.2.6-alpha.1'], ['version', 'v0.2.6'], ['sha', 'HEAD'], ['sha', '']
  ]) assert.throws(() => preflight({ ...base, [field]: value }));
  const rsa = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 });
  assert.throws(() => preflight({ ...base, publicKey: rsa.publicKey.export({ type: 'spki', format: 'pem' }) }), /Ed25519/);
  const temporary = await fs.mkdtemp(path.join(os.tmpdir(), 'morrow-release-fixture-'));
  try {
    const artifact = path.join(temporary, 'test.zip');
    await fs.writeFile(artifact, Buffer.from('ephemeral artifact fixture'));
    const outputDir = path.join(temporary, 'manifest');
    await signRelease({ ...base, artifact, outputDir, privateKey });
    const bytes = await fs.readFile(path.join(outputDir, 'update-manifest-macos-arm64.json'));
    const signature = await fs.readFile(path.join(outputDir, 'update-manifest-macos-arm64.json.sig'), 'utf8');
    assert.equal(verifyManifest(bytes, signature, { publicKey, currentVersion: '0.2.5', platform: 'darwin', arch: 'arm64' }).version, '0.2.6');
    // Same Ed25519/raw-bytes/base64 contract as legacy's dalek publisher.
    assert.match(signature.trim(), /^[A-Za-z0-9+/]{86}==$/);
    assert.equal(Buffer.from(signature.trim(), 'base64').length, 64);
    assert.equal(crypto.verify(null, bytes, crypto.createPublicKey(publicKey), Buffer.from(signature.trim(), 'base64')), true);
    // Fixture signing cannot replace or impersonate the retained production root.
    await assert.rejects(signRelease({ ...base, artifact, outputDir: path.join(temporary, 'legacy-mismatch'), publicKey: legacyPublicKey, privateKey }), /does not match/);
    const other = crypto.generateKeyPairSync('ed25519');
    await assert.rejects(signRelease({ ...base, artifact, outputDir: path.join(temporary, 'mismatch'), privateKey: other.privateKey.export({ type: 'pkcs8', format: 'pem' }) }), /does not match/);
    await assert.rejects(signRelease({ ...base, artifact, outputDir: path.join(temporary, 'missing'), privateKey: '' }), /secret/);
    await assert.rejects(signRelease({ ...base, artifact, outputDir: path.join(temporary, 'missing-buf'), privateKey: Buffer.alloc(0) }), /secret/);
    // Windows Ed25519 manifest signing and verification parity.
    const winArtifact = path.join(temporary, 'Morrow-Mail-Setup.exe');
    await fs.writeFile(winArtifact, Buffer.from('ephemeral windows installer fixture'));
    const winOutDir = path.join(temporary, 'win-manifest');
    await signRelease({ ...base, artifact: winArtifact, outputDir: winOutDir, privateKey, platform: 'win32', arch: 'x64' });
    const winBytes = await fs.readFile(path.join(winOutDir, 'update-manifest-windows-x64.json'));
    const winSig = await fs.readFile(path.join(winOutDir, 'update-manifest-windows-x64.json.sig'), 'utf8');
    assert.equal(verifyManifest(winBytes, winSig, { publicKey, currentVersion: '0.2.5', platform: 'win32', arch: 'x64' }).version, '0.2.6');
    assert.throws(() => verifyManifest(winBytes, winSig, { publicKey, currentVersion: '0.2.5', platform: 'darwin', arch: 'arm64' }), /platform/);
    assert.throws(() => verifyManifest(bytes, signature, { publicKey, currentVersion: '0.2.5', platform: 'win32', arch: 'x64' }), /platform/);
    assert.throws(() => verifyManifest(winBytes, winSig, { publicKey, currentVersion: '0.2.6', platform: 'win32', arch: 'x64' }), /already installed/);
    assert.throws(() => verifyManifest(winBytes, winSig, { publicKey, currentVersion: '0.2.5', highestAcceptedVersion: '0.2.6', platform: 'win32', arch: 'x64' }), /replay/);
    await assert.rejects(signRelease({ ...base, artifact: winArtifact, outputDir: path.join(temporary, 'win-missing'), privateKey: Buffer.alloc(0), platform: 'win32', arch: 'x64' }), /secret/);
  } finally { await fs.rm(temporary, { recursive: true, force: true }); }

  let extractedPath;
  let verified = false;
  let assessed = false;
  const accepted = await verifyReleaseMacos({ artifact: 'fixture.zip', version: '0.2.6',
    extract: async (file, destination) => {
      assert.equal(file, 'fixture.zip');
      extractedPath = destination;
      await fs.mkdir(destination);
      return path.join(destination, 'Morrow Mail.app');
    },
    verify: async (bundle, options) => {
      verified = true;
      assert.equal(bundle, path.join(extractedPath, 'Morrow Mail.app'));
      assert.deepEqual(options, { version: '0.2.6', arch: 'arm64' });
    },
    assess: async bundle => {
      assert.equal(verified, true, 'Integrity must pass before policy assessment');
      assert.equal(bundle, path.join(extractedPath, 'Morrow Mail.app'));
      assessed = true;
    }
  });
  assert.deepEqual(accepted, { integrity: 'verified', platformTrust: 'accepted-on-build-host' });
  assert.equal(verified, true);
  assert.equal(assessed, true);
  await assert.rejects(fs.stat(path.dirname(extractedPath)), { code: 'ENOENT' });
  await assert.rejects(verifyReleaseMacos({ artifact: 'fixture.zip', version: '0.2.6',
    extract: async (file, destination) => { extractedPath = destination; throw new Error('unsafe archive'); },
    verify: async () => assert.fail('Invalid archive must not reach codesign')
  }), /unsafe archive/);
  await assert.rejects(fs.stat(path.dirname(extractedPath)), { code: 'ENOENT' });

  for (const cause of [
    Object.assign(Error('Gatekeeper rejected'), { code: 3, killed: false, signal: null }),
    Object.assign(Error('Gatekeeper timed out'), { code: null, killed: true, signal: 'SIGTERM' })
  ]) {
    const manual = await verifyReleaseMacos({ artifact: 'fixture.zip', version: '0.2.6',
      extract: async (_file, destination) => {
        extractedPath = destination;
        await fs.mkdir(destination);
        return path.join(destination, 'Morrow Mail.app');
      },
      verify: async () => {},
      assess: bundle => assessBundleTrust(bundle, { run: async () => { throw cause; } })
    });
    assert.deepEqual(manual, { integrity: 'verified', platformTrust: 'manual-review-required' });
    await assert.rejects(fs.stat(path.dirname(extractedPath)), { code: 'ENOENT' });
  }
  await assert.rejects(verifyReleaseMacos({ artifact: 'fixture.zip', version: '0.2.6',
    extract: async () => '/fixture.app',
    verify: async () => { throw new Error('broken seal'); },
    assess: async () => assert.fail('Broken seals must not reach policy assessment')
  }), /broken seal/);

  // Exercise the real classification wrapper at the execFile boundary, not a
  // preclassified UPDATE_MANUAL_TRUST mock. Tool faults must fail publication.
  for (const details of [
    { code: 'ENOENT' }, { code: 'EACCES' }, { code: 'EPERM' },
    { code: 1 }, { code: 2 }, { code: 4 }, { code: 9 }, {},
    { code: null, killed: false, signal: 'SIGTERM' },
    { code: null, killed: true, signal: 'SIGKILL' },
    { code: 'ERR_CHILD_PROCESS_STDIO_MAXBUFFER', killed: true, signal: 'SIGTERM' },
    { code: 'ABORT_ERR', killed: true, signal: 'SIGTERM' }
  ]) {
    const cause = Object.assign(Error('unexpected verifier fault'), details);
    await assert.rejects(verifyReleaseMacos({ artifact: 'fixture.zip', version: '0.2.6',
      extract: async (_file, destination) => { extractedPath = destination; await fs.mkdir(destination); return '/fixture.app'; },
      verify: async () => {},
      assess: bundle => assessBundleTrust(bundle, { run: async () => { throw cause; } })
    }), error => error === cause);
    await assert.rejects(fs.stat(path.dirname(extractedPath)), { code: 'ENOENT' });
  }

  // macOS /var -> /private/var (and Windows directory junctions) must not
  // turn valid internal archive links into apparent extraction escapes.
  const aliasRoot = await fs.mkdtemp(path.join(os.tmpdir(), 'morrow-temp-alias-'));
  try {
    const actual = path.join(await fs.realpath(aliasRoot), 'actual');
    const alias = path.join(aliasRoot, 'alias');
    await fs.mkdir(actual);
    await fs.symlink(actual, alias, 'junction');
    await verifyReleaseMacos({ artifact: 'fixture.zip', version: '0.2.6', tempRoot: alias,
      extract: async (_file, destination) => {
        assert.equal(path.dirname(path.dirname(destination)), actual);
        await fs.mkdir(destination);
        return path.join(destination, 'Morrow Mail.app');
      }, verify: async () => {}, assess: async () => {}
    });
    assert.deepEqual(await fs.readdir(actual), [], 'Canonical temporary extraction is cleaned');
  } finally { await fs.rm(aliasRoot, { recursive: true, force: true }); }

  // Structural regression checks for authority boundaries and release ordering.
  const source = (await fs.readFile(path.join(__dirname, '..', '.github/workflows/release.yml'), 'utf8')).replace(/\r\n/g, '\n');
  for (const checkout of [source, source.replace(/\n/g, '\r\n')]) {
  const workflow = checkout.replace(/\r\n/g, '\n');
  const windows = workflow.split('\n  windows:\n')[1].split('\n  macos:\n')[0];
  const macos = workflow.split('\n  macos:\n')[1].split('\n  publish:\n')[0];
  assert.ok(windows.includes("SIGNING_KEY_AVAILABLE: ${{ secrets.MORROW_UPDATE_SIGNING_KEY != '' }}"));
  assert.ok(windows.includes('MORROW_UPDATE_SIGNING_KEY: ${{ secrets.MORROW_UPDATE_SIGNING_KEY }}'));
  assert.ok(windows.includes('node scripts/sign-release-manifest.js --platform windows'));
  assert.ok(windows.indexOf('dist:win -- --publish never') < windows.indexOf('sign-release-manifest.js --platform windows'));
  assert.ok(windows.indexOf('sign-release-manifest.js --platform windows') < windows.indexOf('prepare-release-assets.js --platform windows'));
  assert.ok(windows.indexOf('release-preflight.js') < windows.indexOf('npm ci'));
  assert.ok(!workflow.includes('setuptools'));
  assert.ok(!workflow.includes('better-sqlite3'));
  assert.match(macos, /^    runs-on: macos-15$/m, 'Release uses the standard hosted ARM64 label');
  assert.ok(!/self-hosted|mac-mini/.test(macos), 'Release does not depend on the local runner');
  assert.ok(macos.includes("assert.equal(process.arch, 'arm64')"));
  assert.ok(macos.indexOf('release-preflight.js') < macos.indexOf('npm ci'));
  assert.ok(workflow.indexOf('release-preflight.js') < workflow.indexOf('npm ci'));
  assert.ok(!workflow.includes('--publish always'));
  assert.ok(workflow.includes('dist:win -- --publish never'));
  assert.ok(workflow.includes('dist:mac -- --arm64 --publish never'));
  assert.ok(macos.indexOf('verify-release-macos.js') < macos.indexOf('sign-release-manifest.js'));
  assert.ok(workflow.lastIndexOf('sign-release-manifest.js') < workflow.indexOf('Publish and verify paired release'));
  assert.ok(workflow.indexOf('actions/download-artifact@v4') < workflow.indexOf('Publish and verify paired release'));
  }
  const nativeCheck = yaml.load(await fs.readFile(path.join(__dirname, '..', '.github/workflows/macos-release-check.yml'), 'utf8'), { schema: yaml.JSON_SCHEMA });
  const releaseWorkflow = yaml.load(source, { schema: yaml.JSON_SCHEMA });
  assert.deepEqual(releaseWorkflow.on, { workflow_dispatch: null, push: { tags: ['v*'] } });
  assert.deepEqual(releaseWorkflow.concurrency, { group: 'morrow-release', 'cancel-in-progress': false });
  assert.deepEqual(releaseWorkflow.permissions, { contents: 'read' });
  const { jobs } = releaseWorkflow;
  assert.deepEqual(Object.keys(jobs).sort(), ['macos', 'publish', 'windows']);
  const publisher = jobs.publish;
  assert.deepEqual(publisher.needs.slice().sort(), ['macos', 'windows']);
  assert.equal(publisher.if, undefined, 'Publishing requires successful dependencies');
  assert.deepEqual(publisher.permissions, { contents: 'write' });
  assert.equal(publisher['runs-on'], 'ubuntu-latest');
  assert.equal(jobs.windows['runs-on'], 'windows-2022');
  assert.ok(publisher.steps.some(step => step.run === 'npm ci --ignore-scripts'));
  assert.ok(!JSON.stringify(publisher).includes('secrets.'));
  const actionSteps = (job, action) => job.steps.filter(step => step.uses?.startsWith(`actions/${action}@`));
  for (const job of Object.values(jobs)) {
    assert.deepEqual(actionSteps(job, 'checkout').map(step => step.with), [
      { ref: '${{ github.sha }}', 'persist-credentials': false },
    ]);
  }
  const downloads = actionSteps(publisher, 'download-artifact');
  assert.equal(downloads.length, 2);
  assert.ok(!JSON.stringify(downloads).includes('github.run_attempt'), 'publisher download-artifact must use upstream job outputs instead of github.run_attempt');
  const publishSteps = actionSteps(publisher, 'github-script');
  assert.equal(publishSteps.length, 1);
  const [publishStep] = publishSteps;
  assert.deepEqual(publishStep.env, {
    WINDOWS_RUN_ATTEMPT: '${{ needs.windows.outputs.run_attempt }}',
    MACOS_RUN_ATTEMPT: '${{ needs.macos.outputs.run_attempt }}',
  });
  assert.ok(!publishStep.with.script.includes('${{'), 'publish script reads upstream job attempts from env instead of inline template interpolation');
  assert.match(publishStep.with.script, /await publish\(\{[\s\S]*artifactDirectory:\s*'staging'[\s\S]*platformRunAttempts:/);
  assert.match(publishStep.with.script, /windows:\s*process\.env\.WINDOWS_RUN_ATTEMPT/);
  assert.match(publishStep.with.script, /macos:\s*process\.env\.MACOS_RUN_ATTEMPT/);
  assert.equal(publishStep.if, undefined);
  for (const platform of ['windows', 'macos']) {
    const job = jobs[platform];
    assert.equal(job.needs, undefined, `${platform} must build independently`);
    assert.equal(job.permissions, undefined, `${platform} must inherit read-only permissions`);
    assert.equal(job['continue-on-error'], undefined, `${platform} failure must block publication`);
    assert.ok(job.steps.every(step => !Object.hasOwn(step, 'continue-on-error')));
    assert.equal(actionSteps(job, 'github-script').length, 0);
    assert.deepEqual(job.outputs, {
      artifact_name: '${{ steps.artifact.outputs.artifact_name }}',
      run_attempt: '${{ steps.artifact.outputs.run_attempt }}',
    });
    const artifactStep = job.steps.find(step => step.id === 'artifact');
    assert.ok(artifactStep, `${platform} must define an artifact metadata step`);
    assert.equal(artifactStep.shell, 'bash');
    assert.match(artifactStep.run, new RegExp(`artifact_name=release-${platform}-`));
    assert.match(artifactStep.run, /run_attempt=/);
    assert.match(artifactStep.run, /GITHUB_RUN_ATTEMPT/);
    assert.match(artifactStep.run, /GITHUB_OUTPUT/);
    const uploads = actionSteps(job, 'upload-artifact');
    const directory = `staging/release-${platform}`;
    assert.deepEqual(uploads.map(step => step.with), [
      {
        name: '${{ steps.artifact.outputs.artifact_name }}',
        path: `${directory}/`,
        'if-no-files-found': 'error',
        'retention-days': 7,
      },
    ]);
    assert.ok(job.steps.indexOf(artifactStep) < job.steps.indexOf(uploads[0]));
    const downloadName = `\${{ needs.${platform}.outputs.artifact_name }}`;
    const download = downloads.find(step => step.with.name === downloadName);
    assert.ok(download, `publisher must download ${downloadName}`);
    assert.deepEqual(download.with, { name: downloadName, path: directory });
    assert.ok(publisher.steps.indexOf(download) < publisher.steps.indexOf(publishStep));
  }
  assert.deepEqual(Object.keys(nativeCheck.on), ['pull_request']);
  assert.deepEqual(nativeCheck.on.pull_request.paths, ['.github/workflows/release.yml', '.github/workflows/macos-release-check.yml']);
  assert.deepEqual(nativeCheck.permissions, { contents: 'read' });
  assert.deepEqual(Object.keys(nativeCheck.jobs), ['macos-package']);
  const nativeJob = nativeCheck.jobs['macos-package'];
  assert.equal(nativeJob.permissions, undefined);
  assert.equal(nativeJob['runs-on'], releaseWorkflow.jobs.macos['runs-on']);
  assert.ok(!/pull_request_target|secrets\.|sign-release-manifest\.js|publish-release\.js|upload-artifact/.test(JSON.stringify(nativeCheck)), 'PR packaging never receives release authority or uploads assets');
  const commands = job => job.steps.filter(step => step.run).map(step => step.run);
  const nativeCommands = commands(nativeJob), releaseCommands = commands(releaseWorkflow.jobs.macos);
  const nativeBuild = nativeJob.steps.find(step => step.run === 'npm run dist:mac -- --arm64 --publish never');
  assert.ok(!/setuptools|CSC_FOR_PULL_REQUEST|electron-builder/.test(JSON.stringify(nativeCheck)), 'PR packaging does not retain retired Electron or setuptools steps');
  assert.deepEqual(nativeBuild.env, { CSC_IDENTITY_AUTO_DISCOVERY: 'false' }, 'PR packaging disables certificate discovery without release credentials');
  for (const command of nativeCommands) assert.ok(releaseCommands.includes(command), `PR build matches the release command: ${command}`);
  for (const command of ['npm ci', 'node scripts/check-release-gate.js', 'npm run dist:mac -- --arm64 --publish never', 'node scripts/verify-release-macos.js']) assert.ok(nativeCommands.includes(command));
  assert.ok(nativeCommands.indexOf('npm run dist:mac -- --arm64 --publish never') < nativeCommands.indexOf('node scripts/verify-release-macos.js'));
  const ciWorkflow = yaml.load(await fs.readFile(path.join(__dirname, '..', '.github/workflows/ci.yml'), 'utf8'), { schema: yaml.JSON_SCHEMA });
  assert.deepEqual(ciWorkflow.permissions, { contents: 'read' });
  assert.equal(ciWorkflow.jobs.changes.outputs.macos_release_gate, '${{ steps.classify.outputs.macos_release_gate }}');
  const classifyStep = ciWorkflow.jobs.changes.steps.find(step => step.id === 'classify');
  assert.ok(classifyStep, 'ci.yml changes job must define classify step');
  assert.match(classifyStep.run, /macos_release_gate=/);
  assert.match(classifyStep.run, /release\/\*/);
  assert.match(classifyStep.run, /main/);
  assert.match(classifyStep.run, /\.github\/workflows\/ci\.yml/);
  assert.match(classifyStep.run, /\.github\/workflows\/release\.yml/);
  const macGateJob = ciWorkflow.jobs['macos-release-gate'];
  assert.ok(macGateJob, 'ci.yml must define macos-release-gate job');
  assert.equal(macGateJob.name, 'macOS / release-gate');
  assert.equal(macGateJob.needs, 'changes');
  assert.equal(macGateJob.if, "needs.changes.result == 'success' && needs.changes.outputs.macos_release_gate == 'true'");
  assert.equal(macGateJob['runs-on'], 'macos-15');
  assert.equal(macGateJob['runs-on'], releaseWorkflow.jobs.macos['runs-on']);
  assert.equal(macGateJob.permissions, undefined);
  assert.ok(!/pull_request_target|secrets\.|sign-release-manifest\.js|publish-release\.js|upload-artifact/.test(JSON.stringify(macGateJob)), 'ci.yml macos-release-gate never receives release authority or uploads assets');
  const macGateCommands = commands(macGateJob);
  const macGateBuild = macGateJob.steps.find(step => step.run === 'npm run dist:mac -- --arm64 --publish never');
  assert.ok(macGateBuild, 'macos-release-gate must build macOS ARM64 bundle without publishing');
  assert.deepEqual(macGateBuild.env, { CSC_IDENTITY_AUTO_DISCOVERY: 'false' });
  for (const command of macGateCommands) assert.ok(releaseCommands.includes(command), `ci.yml macos-release-gate command matches release.yml: ${command}`);
  for (const command of ['npm ci', 'node scripts/check-release-gate.js', 'npm run dist:mac -- --arm64 --publish never', 'node scripts/verify-release-macos.js']) assert.ok(macGateCommands.includes(command));
  assert.ok(macGateCommands.indexOf('npm run dist:mac -- --arm64 --publish never') < macGateCommands.indexOf('node scripts/verify-release-macos.js'));
  console.log('Release preflight and signing checks passed (ephemeral fixture keys only)');
})().catch(error => { console.error(error); process.exitCode = 1; });

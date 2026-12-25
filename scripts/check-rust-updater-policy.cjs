"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const manifest = require("./lib/update-manifest");
const { generateProductionNsis } = require("./pack-native-windows");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { cases, expected } = loadParityFixture("updater-policy.json.gz");

function crc32(bytes) {
  let c = 0xffffffff;
  for (const b of bytes) {
    c ^= b;
    for (let i = 0; i < 8; i++) c = (c >>> 1) ^ (0xedb88320 & -(c & 1));
  }
  return (c ^ 0xffffffff) >>> 0;
}

function buildStoredZip(entries) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const [name, content = '', mode = 0o100644] of entries) {
    const n = Buffer.from(name);
    const data = Buffer.from(content);
    const l = Buffer.alloc(30);
    const c = Buffer.alloc(46);
    const sum = crc32(data);
    l.writeUInt32LE(0x04034b50, 0);
    l.writeUInt16LE(20, 4);
    l.writeUInt32LE(sum, 14);
    l.writeUInt32LE(data.length, 18);
    l.writeUInt32LE(data.length, 22);
    l.writeUInt16LE(n.length, 26);

    c.writeUInt32LE(0x02014b50, 0);
    c.writeUInt16LE(0x314, 4);
    c.writeUInt16LE(20, 6);
    c.writeUInt32LE(sum, 16);
    c.writeUInt32LE(data.length, 20);
    c.writeUInt32LE(data.length, 24);
    c.writeUInt16LE(n.length, 28);
    c.writeUInt32LE((mode << 16) >>> 0, 38);
    c.writeUInt32LE(offset, 42);

    locals.push(l, n, data);
    centrals.push(c, n);
    offset += l.length + n.length + data.length;
  }
  const central = Buffer.concat(centrals);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(entries.length, 8);
  end.writeUInt16LE(entries.length, 10);
  end.writeUInt32LE(central.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, central, end]);
}

const { spawnCargo } = require('./fixtures/rust-parity/cargo-run');

function runCargoExample(cargoManifest, example, input) {
  const args = ['run', '--quiet', '--locked', '--manifest-path', cargoManifest, '--example', example];
  const options = { input: JSON.stringify(input), encoding: 'utf8', timeout: 300_000 };
  const res = spawnCargo(args, options);
  assert.ifError(res.error);
  assert.equal(res.status, 0, res.stderr);
  return JSON.parse(res.stdout);
}

function executionE2E(cargoManifest) {
  const e2eRoot = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'morrow-updater-exec-e2e-')));
  if (process.platform !== 'win32') fs.chmodSync(e2eRoot, 0o700);

  const runExec = payload => runCargoExample(cargoManifest, 'execution_e2e', payload);

  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519');
  const wrongKey = crypto.generateKeyPairSync('ed25519').publicKey;
  const spkiBytes = key => [...key.export({ format: 'der', type: 'spki' })];
  const signRelease = (version, archiveBytes, signingKey = privateKey, arch = 'arm64') => {
    const manifestBytes = Buffer.from(JSON.stringify({
      schemaVersion: 1,
      version,
      platform: 'darwin',
      arch,
      url: manifest.artifactURL(version, arch),
      size: archiveBytes.length,
      sha256: crypto.createHash('sha256').update(archiveBytes).digest('hex'),
    }));
    const signature = crypto.sign(null, manifestBytes, signingKey).toString('base64');
    return { manifestBytes: [...manifestBytes], signature };
  };

  const makeInstalledApp = (caseName, version) => {
    const caseDir = path.join(e2eRoot, caseName);
    fs.mkdirSync(caseDir, { recursive: true, mode: 0o700 });
    if (process.platform !== 'win32') fs.chmodSync(caseDir, 0o700);
    const target = path.join(caseDir, 'Morrow Mail.app');
    fs.mkdirSync(path.join(target, 'Contents'), { recursive: true });
    fs.writeFileSync(path.join(target, 'Contents', 'version.txt'), version, 'utf8');
    fs.writeFileSync(path.join(target, 'Contents', 'Info.plist'), `plist-${version}`, 'utf8');
    return { caseDir, target };
  };

  const makeReleaseZip = version => buildStoredZip([
    ['Morrow Mail.app/Contents/version.txt', version, 0o100644],
    ['Morrow Mail.app/Contents/Info.plist', `plist-${version}`, 0o100644],
    ['Morrow Mail.app/Contents/MacOS/Morrow Mail', `bin-${version}`, 0o100755],
  ]);

  let verifiedE2ECases = 0;
  try {
    // 1. Normal signed upgrade on isolated filesystem.
    {
      const { caseDir, target } = makeInstalledApp('normal-upgrade', '1.0.0');
      const zipBytes = makeReleaseZip('2.0.0');
      const artifactSource = path.join(caseDir, 'release-2.0.0.zip');
      fs.writeFileSync(artifactSource, zipBytes);
      const { manifestBytes, signature } = signRelease('2.0.0', zipBytes);

      const res = runExec({
        op: 'execute',
        target,
        artifactSource,
        manifestBytes,
        signature,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '1.0.0',
        expectedVersion: '2.0.0',
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: {
          healthy: true,
          reason: null,
          verifyRelativeFile: 'Contents/version.txt',
          expectedContent: '2.0.0',
        },
      });
      assert.equal(res.ok, true, res.error);
      assert.equal(res.status, 'installed');
      assert.equal(res.version, '2.0.0');
      assert.equal(fs.readFileSync(path.join(target, 'Contents', 'version.txt'), 'utf8'), '2.0.0');
      assert.equal(fs.readFileSync(path.join(res.stagingDir, 'previous.app', 'Contents', 'version.txt'), 'utf8'), '1.0.0');
      const journal = JSON.parse(fs.readFileSync(path.join(res.stagingDir, 'journal.json'), 'utf8'));
      assert.equal(journal.state, 'installed');
      assert.equal(journal.version, '2.0.0');
      if (process.platform !== 'win32') {
        assert.equal(fs.statSync(res.stagingDir).mode & 0o077, 0);
        assert.notEqual(fs.statSync(path.join(target, 'Contents', 'MacOS', 'Morrow Mail')).mode & 0o111, 0);
      }
      verifiedE2ECases++;
    }

    // 2. Signature, key pinning, checksum, downgrade, and replay rejections.
    {
      const { caseDir, target } = makeInstalledApp('reject-auth-hash', '2.0.0');
      const zipBytes = makeReleaseZip('3.0.0');
      const artifactSource = path.join(caseDir, 'release-3.0.0.zip');
      fs.writeFileSync(artifactSource, zipBytes);
      const { manifestBytes, signature } = signRelease('3.0.0', zipBytes);

      const baseReq = {
        op: 'execute',
        target,
        artifactSource,
        manifestBytes,
        signature,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '2.0.0',
        expectedVersion: null,
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
      };

      const wrongKeyRes = runExec({ ...baseReq, key: spkiBytes(wrongKey) });
      assert.equal(wrongKeyRes.ok, false);
      assert.match(wrongKeyRes.error, /signature verification failed/i);

      const prodKeyRes = runExec({ ...baseReq, key: null });
      assert.equal(prodKeyRes.ok, false);
      assert.match(prodKeyRes.error, /signature verification failed/i);

      const tamperedManifest = Buffer.concat([Buffer.from(manifestBytes), Buffer.from('\n')]);
      const tamperedSigRes = runExec({ ...baseReq, manifestBytes: [...tamperedManifest] });
      assert.equal(tamperedSigRes.ok, false);
      assert.match(tamperedSigRes.error, /signature verification failed/i);

      const badZipPath = path.join(caseDir, 'corrupt-3.0.0.zip');
      const corruptZip = Buffer.from(zipBytes);
      corruptZip[corruptZip.length - 1] ^= 0xff;
      fs.writeFileSync(badZipPath, corruptZip);
      const hashMismatchRes = runExec({ ...baseReq, artifactSource: badZipPath });
      assert.equal(hashMismatchRes.ok, false);
      assert.match(hashMismatchRes.error, /checksum mismatch/i);

      const downgradeRes = runExec({ ...baseReq, currentVersion: '4.0.0' });
      assert.equal(downgradeRes.ok, false);
      assert.equal(downgradeRes.code, 'UPDATE_DOWNGRADE');

      const replayRes = runExec({ ...baseReq, highestAcceptedVersion: '3.0.0' });
      assert.equal(replayRes.ok, false);
      assert.equal(replayRes.code, 'UPDATE_REPLAY');

      assert.equal(fs.readFileSync(path.join(target, 'Contents', 'version.txt'), 'utf8'), '2.0.0');
      assert.equal(fs.existsSync(path.join(caseDir, '.morrow-update-v3.0.0', 'previous.app')), false);
      verifiedE2ECases += 6;
    }

    // 3. Symlink and path traversal rejections.
    {
      const { caseDir, target } = makeInstalledApp('reject-traversal-symlink', '2.0.0');
      const escapeZip = buildStoredZip([['Morrow Mail.app/../escaped.txt', 'pwn', 0o100644]]);
      const escapeZipPath = path.join(caseDir, 'escape.zip');
      fs.writeFileSync(escapeZipPath, escapeZip);
      const escapeRel = signRelease('3.0.0', escapeZip);
      const escapeRes = runExec({
        op: 'execute',
        target,
        artifactSource: escapeZipPath,
        ...escapeRel,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '2.0.0',
        expectedVersion: null,
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
      });
      assert.equal(escapeRes.ok, false);
      assert.match(escapeRes.error, /Invalid signed update archive/);
      assert.equal(fs.existsSync(path.join(caseDir, 'escaped.txt')), false);

      const symZip = buildStoredZip([['Morrow Mail.app/Contents/bad-link', '../../outside', 0o120777]]);
      const symZipPath = path.join(caseDir, 'sym-escape.zip');
      fs.writeFileSync(symZipPath, symZip);
      const symRel = signRelease('3.1.0', symZip);
      const symRes = runExec({
        op: 'execute',
        target,
        artifactSource: symZipPath,
        ...symRel,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '2.0.0',
        expectedVersion: null,
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
      });
      assert.equal(symRes.ok, false);
      assert.match(symRes.error, /Invalid signed update archive/);

      const traversalTargetRes = runExec({
        op: 'execute',
        target: `${caseDir}/../${path.basename(caseDir)}/Morrow Mail.app`,
        artifactSource: symZipPath,
        ...symRel,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '2.0.0',
        expectedVersion: null,
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
      });
      assert.equal(traversalTargetRes.ok, false);
      assert.match(traversalTargetRes.error, /Unsafe update filesystem path/);

      if (process.platform !== 'win32') {
        const decoy = path.join(caseDir, 'decoy');
        fs.mkdirSync(decoy);
        const symStaging = path.join(caseDir, '.morrow-update-v3.2.0');
        fs.symlinkSync(decoy, symStaging);
        const validZip = makeReleaseZip('3.2.0');
        const validZipPath = path.join(caseDir, 'valid-3.2.0.zip');
        fs.writeFileSync(validZipPath, validZip);
        const validRel = signRelease('3.2.0', validZip);
        const symStagingRes = runExec({
          op: 'execute',
          target,
          artifactSource: validZipPath,
          ...validRel,
          key: spkiBytes(publicKey),
          platform: 'darwin',
          arch: 'arm64',
          currentVersion: '2.0.0',
          expectedVersion: null,
          highestAcceptedVersion: null,
          interruptAfterBytes: null,
          health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
        });
        assert.equal(symStagingRes.ok, false);
        assert.match(symStagingRes.error, /Unsafe update staging permissions/);
      }
      assert.equal(fs.readFileSync(path.join(target, 'Contents', 'version.txt'), 'utf8'), '2.0.0');
      verifiedE2ECases += 3;
    }

    // 4. Interrupted partial staging -> resume (plus tampered partial staging rejection).
    {
      const { caseDir, target } = makeInstalledApp('interrupted-resume', '2.0.0');
      const zipBytes = makeReleaseZip('3.0.0');
      const artifactSource = path.join(caseDir, 'release-3.0.0.zip');
      fs.writeFileSync(artifactSource, zipBytes);
      const { manifestBytes, signature } = signRelease('3.0.0', zipBytes);

      const interrupted = runExec({
        op: 'execute',
        target,
        artifactSource,
        manifestBytes,
        signature,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '2.0.0',
        expectedVersion: null,
        highestAcceptedVersion: null,
        interruptAfterBytes: 48,
        health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
      });
      assert.equal(interrupted.ok, true, interrupted.error);
      assert.equal(interrupted.status, 'interrupted-staging');
      assert.equal(interrupted.bytesWritten, 48);
      assert.equal(fs.readFileSync(path.join(target, 'Contents', 'version.txt'), 'utf8'), '2.0.0');
      assert.equal(fs.statSync(path.join(interrupted.stagingDir, 'artifact.part')).size, 48);
      assert.equal(JSON.parse(fs.readFileSync(path.join(interrupted.stagingDir, 'journal.json'), 'utf8')).state, 'staging');

      const resumed = runExec({
        op: 'execute',
        target,
        artifactSource,
        manifestBytes,
        signature,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '2.0.0',
        expectedVersion: null,
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: {
          healthy: true,
          reason: null,
          verifyRelativeFile: 'Contents/version.txt',
          expectedContent: '3.0.0',
        },
      });
      assert.equal(resumed.ok, true, resumed.error);
      assert.equal(resumed.status, 'installed');
      assert.equal(resumed.bytesWritten, zipBytes.length);
      assert.equal(fs.readFileSync(path.join(target, 'Contents', 'version.txt'), 'utf8'), '3.0.0');
      assert.equal(fs.readFileSync(path.join(resumed.stagingDir, 'previous.app', 'Contents', 'version.txt'), 'utf8'), '2.0.0');

      // Tampered partial bytes must fail full SHA-256 verification on resume.
      const tampered = makeInstalledApp('interrupted-tampered', '2.0.0');
      const tamperSrc = path.join(tampered.caseDir, 'release-3.0.0.zip');
      fs.writeFileSync(tamperSrc, zipBytes);
      const part1 = runExec({
        op: 'execute',
        target: tampered.target,
        artifactSource: tamperSrc,
        manifestBytes,
        signature,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '2.0.0',
        expectedVersion: null,
        highestAcceptedVersion: null,
        interruptAfterBytes: 48,
        health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
      });
      assert.equal(part1.status, 'interrupted-staging');
      const partFile = path.join(part1.stagingDir, 'artifact.part');
      const partBuf = fs.readFileSync(partFile);
      partBuf[0] ^= 0x55;
      fs.writeFileSync(partFile, partBuf);
      const corruptResume = runExec({
        op: 'execute',
        target: tampered.target,
        artifactSource: tamperSrc,
        manifestBytes,
        signature,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '2.0.0',
        expectedVersion: null,
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
      });
      assert.equal(corruptResume.ok, false);
      assert.match(corruptResume.error, /checksum mismatch/i);
      assert.equal(fs.readFileSync(path.join(tampered.target, 'Contents', 'version.txt'), 'utf8'), '2.0.0');
      verifiedE2ECases += 2;
    }

    // 5. Interrupted mid-swap crash recovery.
    {
      const { caseDir, target } = makeInstalledApp('mid-swap-recovery', '2.0.0');
      const staging = path.join(caseDir, '.morrow-update-v3.0.0');
      fs.mkdirSync(staging, { mode: 0o700 });
      if (process.platform !== 'win32') fs.chmodSync(staging, 0o700);
      fs.renameSync(target, path.join(staging, 'previous.app'));
      const journalFile = path.join(staging, 'journal.json');
      fs.writeFileSync(journalFile, JSON.stringify({
        state: 'swapping',
        version: '3.0.0',
        target,
        sha256: '0'.repeat(64),
        size: 100,
        bytesWritten: 100,
        reason: null,
        pid: process.pid,
      }), { mode: 0o600 });
      if (process.platform !== 'win32') fs.chmodSync(journalFile, 0o600);

      const rec = runExec({ op: 'recover', target, staging, platform: 'darwin' });
      assert.equal(rec.ok, true, rec.error);
      assert.equal(rec.status, 'recovered-rollback');
      assert.equal(fs.readFileSync(path.join(target, 'Contents', 'version.txt'), 'utf8'), '2.0.0');
      assert.equal(JSON.parse(fs.readFileSync(journalFile, 'utf8')).state, 'rolled-back');
      verifiedE2ECases++;
    }

    // 6. Post-swap health check failure -> automatic rollback to previous version.
    {
      const { caseDir, target } = makeInstalledApp('auto-rollback', '3.0.0');
      const zipBytes = makeReleaseZip('4.0.0');
      const artifactSource = path.join(caseDir, 'release-4.0.0.zip');
      fs.writeFileSync(artifactSource, zipBytes);
      const { manifestBytes, signature } = signRelease('4.0.0', zipBytes);

      const rb = runExec({
        op: 'execute',
        target,
        artifactSource,
        manifestBytes,
        signature,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: 'arm64',
        currentVersion: '3.0.0',
        expectedVersion: null,
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: {
          healthy: false,
          reason: 'post-swap-startup-crash',
          verifyRelativeFile: 'Contents/version.txt',
          expectedContent: '4.0.0',
        },
      });
      assert.equal(rb.ok, true, rb.error);
      assert.equal(rb.status, 'rolled-back');
      assert.equal(rb.reason, 'post-swap-startup-crash');
      assert.equal(fs.readFileSync(path.join(target, 'Contents', 'version.txt'), 'utf8'), '3.0.0');
      assert.equal(fs.readFileSync(path.join(rb.stagingDir, 'failed-candidate.app', 'Contents', 'version.txt'), 'utf8'), '4.0.0');
      const journal = JSON.parse(fs.readFileSync(path.join(rb.stagingDir, 'journal.json'), 'utf8'));
      assert.equal(journal.state, 'rolled-back');
      assert.equal(journal.reason, 'post-swap-startup-crash');
      verifiedE2ECases++;
    }

    // 7. macOS real /usr/bin/ditto -c -k Deflate + /usr/bin/codesign --sign - .app E2E (upgrade + rollback).
    if (process.platform === 'darwin') {
      const hostArch = process.arch === 'arm64' ? 'arm64' : 'x64';
      const buildRes = spawnCargo(
        ['build', '--quiet', '--locked', '--manifest-path', cargoManifest, '--example', 'execution_e2e', '--message-format=json'],
        { encoding: 'utf8', maxBuffer: 16 * 1024 * 1024, timeout: 300_000 },
      );
      assert.ifError(buildRes.error);
      assert.equal(buildRes.status, 0, buildRes.stderr);
      const exeArtifact = buildRes.stdout
        .split(/\r?\n/)
        .filter(Boolean)
        .map(line => JSON.parse(line))
        .find(msg => msg.reason === 'compiler-artifact' && msg.target?.name === 'execution_e2e' && msg.executable);
      assert.ok(exeArtifact?.executable, 'Expected compiled execution_e2e binary');

      const srcRoot = path.join(e2eRoot, 'ditto-src');
      const appSrc = path.join(srcRoot, 'Morrow Mail.app');
      fs.mkdirSync(path.join(appSrc, 'Contents', 'MacOS'), { recursive: true });
      fs.mkdirSync(path.join(appSrc, 'Contents', 'Resources'), { recursive: true });
      fs.copyFileSync(exeArtifact.executable, path.join(appSrc, 'Contents', 'MacOS', 'Morrow Mail'));
      fs.chmodSync(path.join(appSrc, 'Contents', 'MacOS', 'Morrow Mail'), 0o755);
      const payloadText = 'Morrow Mail deflated resource payload line\n'.repeat(40);
      fs.writeFileSync(path.join(appSrc, 'Contents', 'Resources', 'payload.txt'), payloadText, 'utf8');
      fs.symlinkSync('payload.txt', path.join(appSrc, 'Contents', 'Resources', 'payload-link.txt'));
      fs.writeFileSync(
        path.join(appSrc, 'Contents', 'Info.plist'),
        `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>com.coke1120.morrow-mail</string>
  <key>CFBundleExecutable</key><string>Morrow Mail</string>
  <key>CFBundleShortVersionString</key><string>5.0.0</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
</dict>
</plist>\n`,
        'utf8',
      );
      execFileSync('/usr/bin/codesign', ['--force', '--sign', '-', appSrc], { stdio: 'pipe' });

      const dittoZipPath = path.join(e2eRoot, 'Morrow-Mail-ditto-5.0.0.zip');
      execFileSync('/usr/bin/ditto', ['-c', '-k', '--keepParent', '--norsrc', '--noextattr', appSrc, dittoZipPath], { stdio: 'pipe' });
      const zipInfoOut = execFileSync('/usr/bin/zipinfo', [dittoZipPath], { encoding: 'utf8' });
      assert.match(zipInfoOut, /\bdef[NFX]\b/, 'Expected real ditto archive to use DEFLATE (method 8)');

      const dittoZipBytes = fs.readFileSync(dittoZipPath);
      const { manifestBytes, signature } = signRelease('5.0.0', dittoZipBytes, privateKey, hostArch);

      const { target } = makeInstalledApp('ditto-upgrade', '4.0.0');
      const okRes = runExec({
        op: 'execute',
        target,
        artifactSource: dittoZipPath,
        manifestBytes,
        signature,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: hostArch,
        currentVersion: '4.0.0',
        expectedVersion: '5.0.0',
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: {
          healthy: true,
          reason: null,
          verifyRelativeFile: 'Contents/Resources/payload.txt',
          expectedContent: payloadText,
        },
      });
      assert.equal(okRes.ok, true, okRes.error);
      assert.equal(okRes.status, 'installed');
      assert.equal(fs.readlinkSync(path.join(target, 'Contents', 'Resources', 'payload-link.txt')), 'payload.txt');
      execFileSync('/usr/bin/codesign', ['--verify', '--deep', '--strict', '--verbose=2', target], { stdio: 'pipe' });

      const { target: rbTarget } = makeInstalledApp('ditto-rollback', '4.0.0');
      const rbRes = runExec({
        op: 'execute',
        target: rbTarget,
        artifactSource: dittoZipPath,
        manifestBytes,
        signature,
        key: spkiBytes(publicKey),
        platform: 'darwin',
        arch: hostArch,
        currentVersion: '4.0.0',
        expectedVersion: '5.0.0',
        highestAcceptedVersion: null,
        interruptAfterBytes: null,
        health: {
          healthy: false,
          reason: 'ditto-post-swap-rollback',
          verifyRelativeFile: 'Contents/Resources/payload.txt',
          expectedContent: payloadText,
        },
      });
      assert.equal(rbRes.ok, true, rbRes.error);
      assert.equal(rbRes.status, 'rolled-back');
      assert.equal(fs.readFileSync(path.join(rbTarget, 'Contents', 'version.txt'), 'utf8'), '4.0.0');
      assert.equal(
        fs.readFileSync(path.join(rbRes.stagingDir, 'failed-candidate.app', 'Contents', 'Resources', 'payload.txt'), 'utf8'),
        payloadText,
      );
      verifiedE2ECases += 2;
    }

    console.log(`Rust updater execution real-filesystem E2E passed (${verifiedE2ECases} cases: upgrade, rejections, traversal/symlink, interrupted resume, mid-swap recovery, auto-rollback).`);
  } finally {
    fs.rmSync(e2eRoot, { recursive: true, force: true });
  }
}

function verifyWindowsFeedUrlsAndNsisContract(cargoManifest) {
  const latestYmlUrl = 'https://github.com/Coke1120/Morrow-Mail/releases/latest/download/latest.yml';
  const setupExeUrl = 'https://github.com/Coke1120/Morrow-Mail/releases/download/v2.2.0/Morrow-Mail-Setup.exe';
  const winManifestUrl = 'https://github.com/Coke1120/Morrow-Mail/releases/download/v2.2.0/update-manifest-windows-x64.json';
  const winSigUrl = 'https://github.com/Coke1120/Morrow-Mail/releases/download/v2.2.0/update-manifest-windows-x64.json.sig';
  const urlResults = runCargoExample(cargoManifest, 'parity', [
    { kind: 'url', input: latestYmlUrl, redirect: false },
    { kind: 'url', input: setupExeUrl, redirect: false },
    { kind: 'url', input: winManifestUrl, redirect: false },
    { kind: 'url', input: winSigUrl, redirect: false },
  ]);
  assert.deepEqual(urlResults, [latestYmlUrl, setupExeUrl, winManifestUrl, winSigUrl]);

  const nsis = generateProductionNsis({
    stageDir: 'C:\\stage',
    outputFile: 'C:\\out\\Morrow-Mail-Setup.exe',
    iconPath: 'C:\\icon.ico',
    version: '2.2.0',
    copyright: 'Copyright (c) 2026',
  });
  assert.ok(nsis.includes('!include "FileFunc.nsh"'), 'production.nsi must include FileFunc.nsh');
  assert.ok(nsis.includes('${GetParameters} $R0'), 'production.nsi must read CLI parameters');
  assert.ok(nsis.includes('${GetOptions} $R0 "/LAUNCH" $R1'), 'production.nsi must check /LAUNCH');
  assert.ok(nsis.includes('Exec \'"$INSTDIR\\${LAUNCHER}"\''), 'production.nsi must launch app when /LAUNCH is passed');
}

async function main() {
  const cargoManifest = path.join(__dirname, "../rust/updater-policy/Cargo.toml");
  const testRes = spawnCargo(['test', '--locked', '--manifest-path', cargoManifest], { encoding: 'utf8', timeout: 300_000 });
  assert.ifError(testRes.error);
  assert.equal(testRes.status, 0, `${testRes.stdout}\n${testRes.stderr}`);

  const actual = runCargoExample(cargoManifest, "parity", cases);
  assert.equal(actual.length, expected.length);
  expected.forEach((exp, index) => assert.deepEqual(actual[index], exp, `updater-policy case ${index + 1} (${cases[index].kind})`));
  console.log(`Rust updater policy matches golden parity fixtures (${cases.length} synthetic cases).`);

  verifyWindowsFeedUrlsAndNsisContract(cargoManifest);
  executionE2E(cargoManifest);
}

main().catch(error => { console.error(error); process.exitCode = 1; });

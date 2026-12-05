'use strict';

const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const crypto = require('node:crypto');
const { EventEmitter } = require('node:events');
const fs = require('node:fs');
const { createRequire } = require('node:module');
const os = require('node:os');
const path = require('node:path');
const { Readable } = require('node:stream');
const { runInNewContext } = require('node:vm');
const auth = require('../host/update-auth');
const download = require('../host/update-download');
const manifest = require('../host/update-manifest');
const { requestRendererQuiescence } = require('../host/update-quiescence');
const trust = require('../host/update-trust');

const cases = [];
async function observe(oracle) {
  try { return await oracle(); }
  catch (error) {
    const message = error.name === 'SyntaxError' ? 'Invalid update manifest JSON.' : error.message;
    return { error: message, code: error.code ?? null };
  }
}
async function compare(label, input, oracle) {
  cases.push({ label, input, expected: await observe(oracle) });
}

function loadOracle(name, { dependencies = {}, exports = '', ...globals } = {}) {
  const filename = require.resolve(`../host/update-${name}`);
  const localRequire = createRequire(filename);
  const module = { exports: {} };
  runInNewContext(`${fs.readFileSync(filename, 'utf8')}\n${exports}`, {
    module, Buffer, setTimeout, clearTimeout, TextDecoder, ...globals,
    require: id => Object.hasOwn(dependencies, id) ? dependencies[id] : localRequire(id),
  }, { filename });
  return module.exports;
}

async function manifests() {
  for (const [left, right] of [
    ['0.0.0', '0.0.0'], ['1.9.0', '1.10.0'], ['2.0.0', '1.999.999'],
    ['1.9007199254740993.0', '1.9007199254740992.0'],
    [`${'9'.repeat(76)}.0.0`, `1${'0'.repeat(75)}.0.0`],
    [`${'9'.repeat(77)}.0.0`, '1.0.0'], ['01.2.3', '1.2.3'],
    ['1.2.3-beta.1', '1.2.3'], ['1.2.3+build', '1.2.3'], ['1.2.3\n', '1.2.3'], ['１.2.3', '1.2.3'],
  ]) {
    await compare(`versions ${JSON.stringify([left, right])}`, { kind: 'version', left, right }, () => manifest.compareVersions(left, right));
  }
  for (const [kind, oracle] of [['artifact-url', manifest.artifactURL], ['manifest-url', manifest.manifestURL]]) {
    for (const [version, arch] of [['1.2.3', 'x64'], ['1.2.3', 'arm64'], ['1.2.3', 'x86'], ['1.2', 'arm64']]) {
      await compare(`${kind} ${version} ${arch}`, { kind, version, arch }, () => oracle(version, arch));
    }
  }

  const exportSpki = key => key.export({ format: 'der', type: 'spki' });
  await compare('fixed production SPKI', { kind: 'trust' }, () => [...exportSpki(crypto.createPublicKey(trust.publicKey))]);
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519');
  const wrongKey = crypto.generateKeyPairSync('ed25519').publicKey;
  const body = Buffer.from('synthetic archive');
  const sha256 = bytes => crypto.createHash('sha256').update(bytes).digest('hex');
  const version = '1.2.3';
  const release = {
    schemaVersion: 1, version, platform: 'darwin', arch: 'arm64', url: manifest.artifactURL(version, 'arm64'),
    size: body.length, sha256: sha256(body),
  };
  const json = changes => JSON.stringify({ ...release, ...changes });
  const encoded = json();
  const sign = bytes => crypto.sign(null, Buffer.from(bytes), privateKey).toString('base64');

  let fixtureArtifact;
  const { validateArtifact } = loadOracle('manifest', { dependencies: { 'node:fs': {
    constants: fs.constants,
    promises: { async open(file, flags) {
      assert.equal(file, 'fixture.zip');
      assert.equal(flags, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW);
      const { size, isFile, stream } = fixtureArtifact;
      return {
        async stat() { return { size, isFile: () => isFile }; },
        async *createReadStream() { yield stream; },
        async close() {},
      };
    } },
  } } });

  async function signed(label, data = encoded, { signature = sign(data), key = publicKey, changes = {}, artifact } = {}) {
    const bytes = Buffer.from(data);
    const der = key && exportSpki(key);
    const options = { platform: 'darwin', arch: 'arm64', currentVersion: '1.2.2', ...changes };
    const observation = artifact && { isFile: artifact.isFile, size: artifact.size, bytesRead: artifact.stream.length, sha256: sha256(artifact.stream) };
    await compare(label, { kind: 'manifest', bytes: [...bytes], signature, key: der && [...der], options, artifact: observation }, async () => {
      const nodeKey = der ? { key: der, format: 'der', type: 'spki' } : trust.publicKey;
      const verified = manifest.verifyManifest(bytes, signature, { ...options, publicKey: nodeKey });
      if (!artifact) return verified;
      fixtureArtifact = artifact;
      return validateArtifact('fixture.zip', verified);
    });
  }

  await signed('authenticated manifest');
  await signed('authenticated x64 manifest', json({ arch: 'x64', url: manifest.artifactURL(version, 'x64') }), { changes: { arch: 'x64' } });
  await signed('wrong fixture key', encoded, { key: wrongKey });
  await signed('fixture signature refused by production key', encoded, { key: null });
  await signed('altered signed bytes', `${encoded}\n`, { signature: sign(encoded) });
  await signed('UTF-8 BOM signed as part of the message', `\ufeff${encoded}`);
  await signed('BOM added after signing', `\ufeff${encoded}`, { signature: sign(encoded) });
  await signed('invalid UTF-8', Buffer.from([0x7b, 0xff, 0x7d]));
  await signed('two initial BOMs', `\ufeff\ufeff${encoded}`);
  await signed('empty bytes', '');
  await signed('exact manifest byte limit', encoded.padEnd(manifest.MANIFEST_LIMIT));
  await signed('manifest byte limit plus one', encoded.padEnd(manifest.MANIFEST_LIMIT + 1));
  await signed('BOM counts toward the byte limit', `\ufeff${encoded.padEnd(manifest.MANIFEST_LIMIT - 2)}`);

  const signature = sign(encoded);
  await signed('signature with Node whitespace', encoded, { signature: `\ufeff${signature}\r\n` });
  await signed('signature exactly 100 code units', encoded, { signature: signature.padEnd(100) });
  await signed('overlong signature', encoded, { signature: signature.padEnd(101) });
  await signed('signature must be padded base64', encoded, { signature: signature.slice(0, -2) });
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  await signed('base64 unused bits match Buffer decoding', encoded, { signature: `${signature.slice(0, 85)}${alphabet[alphabet.indexOf(signature[85]) | 1]}==` });

  for (const [label, changes] of [
    ['version expectation', { expectedVersion: '1.2.4' }], ['platform mismatch', { platform: 'linux' }],
    ['architecture mismatch', { arch: 'x64' }], ['already installed', { currentVersion: version }],
    ['downgrade', { currentVersion: '1.2.4' }], ['replay at high-water mark', { highestAcceptedVersion: version }],
    ['replay below high-water mark', { highestAcceptedVersion: '1.2.4' }],
    ['empty optional versions', { expectedVersion: '', highestAcceptedVersion: '' }],
  ]) await signed(label, encoded, { changes });
  const large = '1.9007199254740993.0';
  await signed('lossless signed version ordering', json({ version: large, url: manifest.artifactURL(large, 'arm64') }), {
    changes: { currentVersion: '1.9007199254740992.0' },
  });

  for (const [label, data] of [
    ['array instead of object', '[]'], ['malformed JSON', '{'], ['unknown field', json({ extra: true })],
    ['invalid schema number', json({ schemaVersion: '1' })], ['invalid version type', json({ version: 1 })],
    ['untrusted artifact source', json({ url: 'https://example.invalid/fixture.zip' })],
    ['mismatched artifact tag', json({ url: manifest.artifactURL('1.2.4', 'arm64') })],
    ['archive size limit', json({ size: manifest.ARCHIVE_LIMIT })],
    ['archive over limit', json({ size: manifest.ARCHIVE_LIMIT + 1 })],
    ['fractional size', json({ size: 1.5 })], ['string size', json({ size: '1' })],
    ['exponent and rounded JSON numbers', encoded.replace('"schemaVersion":1', '"schemaVersion":1.00000000000000001').replace(`"size":${body.length}`, '"size":3e0')],
    ['numeric overflow', encoded.replace(`"size":${body.length}`, '"size":1e10000')],
    ['numeric underflow', encoded.replace(`"size":${body.length}`, '"size":1e-10000')],
    ['negative zero size', encoded.replace(`"size":${body.length}`, '"size":-0')],
    ['duplicate field uses last value', encoded.replace('"schemaVersion":1', '"schemaVersion":"\\ud800","schemaVersion":1')],
    ['digest requires lowercase', json({ sha256: release.sha256.toUpperCase() })],
  ]) await signed(label, data);

  for (const [label, override] of [
    ['artifact size and digest', {}], ['artifact non-file', { isFile: false }],
    ['artifact stat size mismatch', { size: body.length + 1 }],
    ['artifact short read', { stream: body.subarray(1) }],
    ['artifact digest mismatch', { stream: Buffer.alloc(body.length) }],
  ]) await signed(label, encoded, { artifact: { size: body.length, isFile: true, stream: body, ...override } });
}

async function downloadsAndAuth() {
  const initial = `${manifest.RELEASE_ROOT}latest/download/update-manifest-macos-arm64.json`;
  const asset = 'https://release-assets.githubusercontent.com/github-production-release-asset/1/fixture?sig=fixture';
  for (const [input, redirect] of [
    [initial, false], [manifest.artifactURL('1.2.3', 'x64'), false],
    [`${manifest.manifestURL('1.2.3', 'x64')}.sig`, false],
    [`${manifest.RELEASE_ROOT}download/v${'9'.repeat(81)}.0.0/Morrow-Mail-x64-mac.zip`, false],
    [asset, false], [asset, true], [asset.replace('.com/', '.com:443/'), true], [`${asset}#`, true],
    [`${initial}?query=fixture`, false], [`${initial}#`, false], [initial.replace('https:', 'http:'), false],
    [asset.replace('.com/', '.com:444/'), true], [`${asset}#fragment`, true],
    [asset.replace('https://', 'https://fixture@'), true],
    [asset.replace('github-production-release-asset/', 'other/'), true],
    [asset.replace('.com/', '.com.example.invalid/'), true], ['relative/path', false],
  ]) await compare(`URL ${redirect} ${input}`, { kind: 'url', input, redirect }, () => download.allowedURL(input, redirect).href);

  async function transfer(location, followed) {
    const requests = [];
    await download.fetchBytes(initial, { maxBytes: 1, request(url, { headers }, callback) {
      const index = requests.length;
      requests.push({ url: url.href, headers });
      const response = Readable.from([]);
      response.statusCode = index <= followed ? 302 : 200;
      response.headers = { location: index < followed ? initial : location };
      callback(response);
      return new EventEmitter();
    } });
    return requests;
  }
  for (const [location, followed] of [
    [asset, 0], [asset, 3], [asset, 4], [null, 0], ['https://example.invalid/fixture', 0],
    ['/Coke1120/Morrow-Mail/releases/download/v1.2.3/update-manifest-macos-arm64.json', 0],
  ]) {
    await compare(`redirect ${followed} ${location}`, { kind: 'redirect', input: initial, location, followed },
      async () => (await transfer(location, followed)).at(-1).url);
  }
  const requests = await transfer(asset, 0);
  assert.deepEqual(requests[0].headers, requests[1].headers);
  await compare('fixed anonymous request headers', { kind: 'headers' }, () => requests[0].headers);
  await compare('public feed', { kind: 'feed' }, () => auth.githubFeed());
  for (const [message, status] of [
    ['ghp_fixture gho_fixture ghu_fixture ghs_fixture ghr_fixture github_pat_fixture Bearer opaque_fixture'],
    ['github_pat_prefixghp_fixture', 500], ['Proxy bEaReR\ufeffopaque; retry'],
    ['HTTP 401 reason ghp_fixture'], ['statusCode=403 because proxy'], ['403 word'], ['HTTP 401', 500],
    ['status 403', 0], ['anonymous request', 401], ['limited', 429], ['rate-limit; Forbidden'],
    ['secondary rate throttling'], ['Bad credentials'], ['network not available'], [''],
  ]) await compare(`auth case ${cases.length}`, { kind: 'auth', message, status },
    () => auth.explainUpdateError(status === undefined ? message : { message, statusCode: status }));
}

async function gates() {
  let nowMs = 100;
  let timer;
  const { createGate } = loadOracle('quiescence', {
    Date: { now: () => nowMs },
    setTimeout: (wake, delay) => { timer = { wake, at: nowMs + delay }; },
  });
  const gate = createGate();
  let releaseDetached;
  let detached;
  gate.run(() => {
    detached = new Promise(resolve => { releaseDetached = resolve; }).then(() => gate.run(() => true));
  });
  for (const expire of [true, false]) {
    const timeoutMs = 10;
    let release;
    const work = gate.run(async () => {
      await new Promise(resolve => { release = resolve; });
      if (!expire) {
        await compare('active nested write during preparation', { kind: 'admit', closed: gate.closed, activeParent: true },
          () => gate.run(() => { assert.equal(gate.pending, 2); return true; }));
      }
    });
    const begin = { kind: 'prepare', closed: gate.closed, nowMs, timeoutMs };
    let state = 'wait';
    const prepared = observe(async () => { await gate.prepare({ timeoutMs }); return 'ready'; })
      .then(result => { state = result; });
    assert.equal(gate.closed, true);
    const { at: deadlineMs, wake } = timer;
    await compare('preparation deadline', begin, () => deadlineMs);
    if (expire) {
      await compare('closed admission rejects a new write', { kind: 'admit', closed: gate.closed, activeParent: false }, () => gate.run(() => true));
      await compare('completed admission rejects detached work', { kind: 'admit', closed: gate.closed, activeParent: false }, () => {
        releaseDetached();
        return detached;
      });
      await compare('duplicate preparation', { ...begin, closed: gate.closed }, () => gate.prepare());
      await compare('pending work waits', { kind: 'drain', pending: gate.pending, nowMs, deadlineMs }, () => state);
    } else {
      release();
      await work;
    }
    nowMs = deadlineMs;
    wake();
    await prepared;
    await compare(expire ? 'pending work at the deadline denies restart' : 'drained work permits restart',
      { kind: 'drain', pending: gate.pending, nowMs, deadlineMs }, () => state);
    assert.equal(gate.closed, true);
    gate.resume();
    if (expire) { release(); await work; }
  }
  await compare('resumed admission', { kind: 'admit', closed: gate.closed, activeParent: false }, () => gate.run(() => true));
  assert.equal(gate.pending, 0);

  function renderer() {
    const ipc = new EventEmitter();
    const contents = new EventEmitter();
    const sent = [];
    contents.isDestroyed = () => false;
    contents.mainFrame = {};
    contents.send = (channel, payload) => sent.push({ channel, ...payload });
    const win = { isDestroyed: () => false, webContents: contents };
    const preparation = requestRendererQuiescence(win, ipc);
    const { nonce } = sent[0];
    function reply(sameSender, mainFrame, replyNonce, ok) {
      ipc.emit('host:updatePrepared', {
        sender: sameSender ? contents : {}, senderFrame: mainFrame ? contents.mainFrame : {},
      }, { nonce: replyNonce, ok });
    }
    return { ipc, win, preparation, nonce, reply };
  }

  await compare('renderer window required', { kind: 'renderer-start', windowAvailable: false, alreadyPreparing: false },
    () => requestRendererQuiescence(null, new EventEmitter()));
  const busy = renderer();
  await compare('duplicate renderer preparation', { kind: 'renderer-start', windowAvailable: true, alreadyPreparing: true },
    () => requestRendererQuiescence(busy.win, busy.ipc));
  busy.reply(true, true, busy.nonce, true);
  (await busy.preparation)();

  for (const [label, sameSender, mainFrame, correctNonce, ok] of [
    ['approved', true, true, true, true], ['refused', true, true, true, false],
    ['non-boolean approval', true, true, true, 1], ['wrong sender', false, true, true, true],
    ['subframe', true, false, true, true], ['wrong nonce', true, true, false, true],
  ]) {
    const { ipc, preparation, nonce, reply } = renderer();
    const replyNonce = correctNonce ? nonce : 'fixture-nonce';
    await compare(`renderer ${label}`, { kind: 'renderer-reply', sameSender, mainFrame, nonce, replyNonce, ok }, async () => {
      reply(sameSender, mainFrame, replyNonce, ok);
      const ignored = ipc.listenerCount('host:updatePrepared') === 1;
      if (ignored) reply(true, true, nonce, true);
      (await preparation)();
      return ignored ? 'ignored' : 'approved';
    });
    assert.equal(ipc.listenerCount('host:updatePrepared'), 0);
  }
}

async function launcherRules() {
  const parent = '/Applications';
  const target = `${parent}/Morrow Mail.app`;
  const staging = `${parent}/.morrow-update-fixture`;
  const uid = 501;
  const stageStat = { kind: 'directory', uid, gid: 20, mode: 0o40700 };
  const parentStat = { kind: 'directory', uid: 0, gid: 80, mode: 0o40775 };
  const baseline = { kind: 'staging', staging, target, parent, realParent: parent, parentStat, stageStat, platform: 'darwin', uid, acl: '' };
  const env = { HOME: '/fixture', TMPDIR: '/fixture/temp', LANG: 'zh_HK.UTF-8', LC_ALL: '', PATH: '/fixture/bin',
    GH_TOKEN: 'ghp_fixture', DYLD_INSERT_LIBRARIES: 'fixture', NODE_OPTIONS: 'fixture', ELECTRON_RUN_AS_NODE: 'fixture' };
  let active = baseline;
  let config;
  const stats = stat => ({ ...stat, isFile: () => stat.kind === 'file',
    isDirectory: () => stat.kind === 'directory', isSymbolicLink: () => stat.kind === 'symlink' });
  // Use the launcher's real rules with host observations held in memory.
  const launcher = loadOracle('launcher', {
    exports: 'module.exports.startupContext = startupContext;',
    process: { get platform() { return active.platform; }, getuid: () => active.uid, env },
    dependencies: {
      'node:path': path.posix,
      './update-installer': {},
      'node:fs/promises': {
        async realpath() { return active.realParent; },
        async stat() { return stats(active.parentStat); },
        async lstat(file) {
          return stats(file.endsWith('/config.json') ? { ...stageStat, kind: 'file', mode: 0o600, size: 256 } : active.stageStat);
        },
        async readFile(file) {
          assert.equal(file, `${staging}/config.json`);
          return JSON.stringify(config);
        },
      },
      'node:child_process': {
        execFile(file, args, _options, callback) {
          assert.equal(file, '/bin/ls');
          assert.deepEqual([...args], ['-lde', active.parent]);
          callback(null, { stdout: active.acl });
        },
      },
    },
  });

  const homeApps = '/fixture/Applications';
  for (const [label, changes] of [
    ['trusted Applications sibling', {}],
    ['trusted user-owned sibling', { parent: homeApps, realParent: homeApps, target: `${homeApps}/Morrow Mail.app`,
      staging: `${homeApps}/.morrow-update-fixture`, parentStat: stageStat }],
    ['target needs canonical path', { target: `${parent}/./Morrow Mail.app` }],
    ['refuse non-sibling', { staging: '/fixture/.morrow-update-fixture' }], ['refuse wrong prefix', { staging: `${parent}/fixture` }],
    ['refuse other group', { parentStat: { ...parentStat, gid: 20 } }], ['refuse world write', { parentStat: { ...parentStat, mode: 0o40777 } }],
    ['admin exception requires macOS', { platform: 'linux' }], ['refuse symlink parent', { realParent: '/fixture/Applications' }],
    ['refuse allow ACL', { acl: 'permissions\n 0: group:fixture allow write\n' }],
    ['accept deny ACL', { acl: 'permissions\n 0: group:fixture deny write\n' }],
    ['refuse foreign staging owner', { stageStat: { ...stageStat, uid: 502 } }],
    ['refuse symlink staging', { stageStat: { ...stageStat, kind: 'symlink' } }],
    ['refuse shared staging', { stageStat: { ...stageStat, mode: 0o40750 } }],
  ]) {
    active = { ...baseline, ...changes };
    await compare(label, active, async () => { await launcher.validateStaging(active.staging, active.target); return true; });
  }
  for (const stat of [
    { ...stageStat, kind: 'file', mode: 0o100600 }, { ...stageStat, kind: 'file', mode: 0o100640 }, stageStat,
  ]) {
    active = { ...baseline, stageStat: stat };
    await compare(`private receipt ${stat.kind} ${stat.mode}`, { kind: 'private-path', stat, directory: false, uid },
      async () => { await launcher.privatePath(staging, false); return true; });
  }
  active = baseline;
  for (const file of [target, `${staging}/previous.app`, `${staging}/nested/path/app`, `${staging}/nested/path/too/deep`,
    staging, `${parent}/.app`, `${target}/Contents`, `${parent}/../fixture.app`, `${parent}/fixture.app/`, '/fixture/Morrow Mail.app']) {
    await compare(`privileged path ${file}`, { kind: 'privileged-path', path: file }, () => launcher.allowedPrivilegedPath(file));
  }

  const nonce = 'a'.repeat(64);
  const version = '1.2.3';
  const argv = [`--morrow-update-receipt=${staging}/receipt.json`, `--morrow-update-nonce=${nonce}`];
  const record = { target, version, nonce };
  for (const [label, args, stored] of [
    ['normal startup', ['--unrelated'], record], ['authenticated startup receipt', argv, record],
    ['missing nonce', [argv[0]], record], ['duplicate receipt argument', [...argv, argv[0]], record],
    ['uppercase nonce', [argv[0], `--morrow-update-nonce=${nonce.toUpperCase()}`], record],
    ['unexpected receipt name', [argv[0].replace('receipt.json', 'other.json'), argv[1]], record],
    ['receipt outside staging', [argv[0].replace(`${staging}/`, `${parent}/`), argv[1]], record],
    ['receipt config version mismatch', argv, { ...record, version: '1.2.2' }],
    ['receipt config nonce mismatch', argv, { ...record, nonce: 'b'.repeat(64) }],
  ]) {
    config = stored;
    const input = { kind: 'startup', argv: args, target, version, config };
    await compare(label, input, () => launcher.startupContext(input));
  }
  for (const runAsNode of [false, true]) {
    await compare(`child environment helper=${runAsNode}`, { kind: 'environment', env, runAsNode }, () => launcher.childEnvironment(runAsNode));
  }
}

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

function runCargoExample(cargoManifest, example, input) {
  const args = ['run', '--quiet', '--locked', '--manifest-path', cargoManifest, '--example', example];
  const options = { input: JSON.stringify(input), encoding: 'utf8', timeout: 300_000 };
  let res = spawnSync(process.env.CARGO || 'cargo', [...args, '--offline'], options);
  if (res.status !== 0 && /using offline mode|attempting to make an HTTP request, but --offline|offline mode/i.test(res.stderr ?? '')) {
    res = spawnSync(process.env.CARGO || 'cargo', args, options);
  }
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
  const signRelease = (version, archiveBytes, signingKey = privateKey) => {
    const manifestBytes = Buffer.from(JSON.stringify({
      schemaVersion: 1,
      version,
      platform: 'darwin',
      arch: 'arm64',
      url: manifest.artifactURL(version, 'arm64'),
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

    console.log(`Rust updater execution real-filesystem E2E passed (${verifiedE2ECases} cases: upgrade, rejections, traversal/symlink, interrupted resume, mid-swap recovery, auto-rollback).`);
  } finally {
    fs.rmSync(e2eRoot, { recursive: true, force: true });
  }
}

async function main() {
  await manifests();
  await downloadsAndAuth();
  await gates();
  await launcherRules();

  const cargoManifest = path.join(__dirname, '../rust/updater-policy/Cargo.toml');
  const actual = runCargoExample(cargoManifest, 'parity', cases.map(({ input }) => input));
  assert.equal(actual.length, cases.length);
  cases.forEach(({ label, expected }, index) => assert.deepEqual(actual[index], structuredClone(expected), label));
  console.log(`Rust updater policy matches the Node host (${cases.length} synthetic cases).`);

  executionE2E(cargoManifest);
}

main().catch(error => { console.error(error); process.exitCode = 1; });

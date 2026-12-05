'use strict';

const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const crypto = require('node:crypto');
const { EventEmitter } = require('node:events');
const fs = require('node:fs');
const { createRequire } = require('node:module');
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

async function main() {
  await manifests();
  await downloadsAndAuth();
  await gates();
  await launcherRules();

  const cargoManifest = path.join(__dirname, '../rust/updater-policy/Cargo.toml');
  const rust = spawnSync('cargo', ['run', '--quiet', '--offline', '--locked', '--manifest-path', cargoManifest, '--example', 'parity'], {
    input: JSON.stringify(cases.map(({ input }) => input)),
    encoding: 'utf8',
    timeout: 120_000,
  });
  assert.ifError(rust.error);
  assert.equal(rust.status, 0, rust.stderr);
  const actual = JSON.parse(rust.stdout);
  assert.equal(actual.length, cases.length);
  cases.forEach(({ label, expected }, index) => assert.deepEqual(actual[index], structuredClone(expected), label));
  console.log(`Rust updater policy matches the Node host (${cases.length} synthetic cases).`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });

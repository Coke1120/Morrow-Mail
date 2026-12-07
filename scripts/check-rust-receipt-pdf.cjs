"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { createLocalMessageLinks } = require("./fixtures/rust-parity/local-message-link");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("receipt-pdf.json.gz");

const root = path.join(__dirname, "..");

function runParity(items) {
  const result = spawnSync(process.env.CARGO || "cargo", ["run", "--locked", "--quiet", "--manifest-path",
    path.join(root, "rust/receipt-pdf/Cargo.toml"), "--example", "parity"], {
    input: JSON.stringify(items), encoding: "utf8", maxBuffer: 8 * 1024 * 1024, timeout: 180_000,
  });
  assert.equal(result.status, 0, result.stderr || result.error?.message);
  if (result.error) throw result.error;
  return JSON.parse(result.stdout);
}

function flipEnvelopeBit(link, offsetFromStart) {
  const prefix = "morrow-message://open/v1/";
  const buf = Buffer.from(link.slice(prefix.length), "base64url");
  const idx = offsetFromStart >= 0 ? offsetFromStart : buf.length + offsetFromStart;
  buf[idx] ^= 0x01;
  return prefix + buf.toString("base64url");
}

function crossInteropLinks() {
  const proof = "a1".repeat(32);
  const metaProof = "b2".repeat(32);
  const nodeDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-node-seal-")));
  const rustDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-seal-")));
  const otherDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-other-key-")));
  const copiedDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-copied-key-")));
  const badKeyDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-bad-key-")));

  try {
    let nodeCurrent = proof;
    const nodeLinks = createLocalMessageLinks({
      profileDir: nodeDir,
      readProof(_target, options) {
        return options?.metadataProof ? metaProof : nodeCurrent;
      },
    });
    const nodeSealed = nodeLinks.mint({ accountId: "郵箱", messageId: "訊息🔒" });
    const nodeSealedMeta = nodeLinks.mint({ accountId: "acct@example.test", messageId: "msg-meta" }, { metadataProof: true });
    assert.ok(nodeSealed && nodeSealedMeta);

    const [rNode, rNodeMeta, rRustSeal] = runParity([
      { op: "linkResolve", profileDir: nodeDir, link: nodeSealed, current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: nodeSealedMeta, current: metaProof },
      { op: "linkSeal", profileDir: rustDir, accountId: "郵箱-rust", messageId: "訊息-rust", proof, metadataProof: false },
    ]);
    assert.deepEqual(rNode, { target: { accountId: "郵箱", messageId: "訊息🔒" }, proofRequest: ["郵箱", "訊息🔒", false] });
    assert.deepEqual(rNodeMeta, { target: { accountId: "acct@example.test", messageId: "msg-meta" }, proofRequest: ["acct@example.test", "msg-meta", true] });
    assert.ok(rRustSeal.link && rRustSeal.link.startsWith("morrow-message://open/v1/"), JSON.stringify(rRustSeal));

    if (process.platform !== "win32") {
      const rustKeyStat = fs.statSync(path.join(rustDir, "local-message-link.key"));
      assert.equal(rustKeyStat.mode & 0o777, 0o600);
    }
    const rustLinks = createLocalMessageLinks({
      profileDir: rustDir,
      readProof(target, options) {
        assert.equal(target.accountId, "郵箱-rust");
        assert.equal(target.messageId, "訊息-rust");
        assert.equal(options.metadataProof, false);
        return proof;
      },
    });
    assert.deepEqual(rustLinks.resolve(rRustSeal.link), { accountId: "郵箱-rust", messageId: "訊息-rust" });

    const otherLinks = createLocalMessageLinks({ profileDir: otherDir, readProof: () => proof });
    assert.ok(otherLinks.mint({ accountId: "a", messageId: "m" }));
    fs.copyFileSync(path.join(nodeDir, "local-message-link.key"), path.join(copiedDir, "local-message-link.key"));
    if (process.platform !== "win32") {
      fs.chmodSync(path.join(copiedDir, "local-message-link.key"), 0o600);
    }

    const tamperedCt = flipEnvelopeBit(nodeSealed, -1);
    const tamperedTag = flipEnvelopeBit(nodeSealed, 12);
    assert.equal(nodeLinks.resolve(tamperedCt), null);
    assert.equal(nodeLinks.resolve(tamperedTag), null);

    const traversalDir = `${nodeDir}${path.sep}..${path.sep}${path.basename(nodeDir)}`;
    const negativeCases = [
      { op: "linkResolve", profileDir: nodeDir, link: tamperedCt, current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: tamperedTag, current: proof },
      { op: "linkResolve", profileDir: otherDir, link: nodeSealed, current: proof },
      { op: "linkResolve", profileDir: copiedDir, link: nodeSealed, current: proof },
      { op: "linkResolve", profileDir: traversalDir, link: nodeSealed, current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: "morrow-message://open/v2/bad", current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: `${nodeSealed}?x=1`, current: proof },
      { op: "linkResolve", profileDir: nodeDir, link: nodeSealed, current: "c".repeat(64) },
    ];
    const negativeResults = runParity(negativeCases);
    for (const [idx, res] of negativeResults.entries()) {
      assert.ok(res.error && !res.target, `Negative case ${idx} unexpectedly succeeded: ${JSON.stringify(res)}`);
    }
    assert.equal(negativeResults[0].proofRequest, null);
    assert.equal(negativeResults[1].proofRequest, null);
    assert.equal(negativeResults[2].proofRequest, null);
    assert.equal(negativeResults[3].proofRequest, null);
    assert.equal(negativeResults[7].error, "Local message link proof mismatch");

    const badKeyPath = path.join(badKeyDir, "local-message-link.key");
    fs.mkdirSync(badKeyPath);
    const [dirKeyRes] = runParity([{ op: "linkResolve", profileDir: badKeyDir, link: nodeSealed, current: proof }]);
    assert.equal(dirKeyRes.error, "Invalid local message link key");
    fs.rmdirSync(badKeyPath);

    if (process.platform !== "win32") {
      fs.copyFileSync(path.join(nodeDir, "local-message-link.key"), badKeyPath);
      fs.chmodSync(badKeyPath, 0o644);
      const [modeRes] = runParity([{ op: "linkResolve", profileDir: badKeyDir, link: nodeSealed, current: proof }]);
      assert.equal(modeRes.error, "Invalid local message link key");

      fs.rmSync(badKeyPath);
      fs.symlinkSync(path.join(nodeDir, "local-message-link.key"), badKeyPath);
      const [symRes] = runParity([{ op: "linkResolve", profileDir: badKeyDir, link: nodeSealed, current: proof }]);
      assert.equal(symRes.error, "Invalid local message link key");
    }
  } finally {
    for (const d of [nodeDir, rustDir, otherDir, copiedDir, badKeyDir]) {
      fs.rmSync(d, { recursive: true, force: true });
    }
  }
}

async function main() {
  const actual = runParity(requests);
  assert.equal(actual.length, expected.length);
  for (const [index, value] of actual.entries()) {
    assert.deepEqual(value, expected[index], `${requests[index].op} fixture ${index + 1}`);
  }
  crossInteropLinks();
  console.log(`Matched ${actual.length} receipt document, preview and local message link fixtures (including bidirectional AEAD interop).`);
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});

"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const { tmpdir } = require("node:os");
const path = require("node:path");
const { Persistence } = require("./fixtures/rust-parity/morrowj1");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { probes } = loadParityFixture("mbox-archive.json.gz");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const root = path.resolve(__dirname, "..");
const rustDir = path.join(root, "rust");
const targetDir = resolveTargetDir(root, "rust/mbox-archive");
const bytes = buffer => Array.from(buffer);
const sha = buffer => createHash("sha256").update(buffer).digest("hex");
const key = buffer => `mbox-v1:${sha(buffer)}`;
const first = Buffer.concat([Buffer.from("From: sender@fixture.invalid\r\nSubject: CRLF\r\n\r\nFrom body\r\n>>From quoted\n"),
  Buffer.from([0, 255, 13, 10])]);
const second = Buffer.from("Subject: LF\n\nSecond body\n");

function child(program, args, input) {
  const result = spawnSync(program, args, { input, encoding: "utf8", maxBuffer: 8 * 1024 ** 2, timeout: 120_000 });
  assert.ifError(result.error);
  return result;
}

function build(crate, name, args) {
  const result = child("cargo", ["build", "--locked", "--manifest-path", path.join(rustDir, crate, "Cargo.toml"),
    "--target-dir", targetDir, "--message-format=json", ...args]);
  const events = result.stdout.trim().split("\n").filter(Boolean).map(line => JSON.parse(line));
  assert.equal(result.status, 0, result.stderr + events.map(event => event.message?.rendered || "").join(""));
  const artifact = events
    .find(event => event.reason === "compiler-artifact" && event.target.name === name && event.executable);
  assert.ok(artifact, `Missing Cargo executable for ${name}`);
  return artifact.executable;
}

async function usePersistence(file, work) {
  let db;
  const store = new Persistence(file);
  try {
    db = await store.open();
    return await work(store, db);
  } finally {
    db?.close();
    await store.close();
  }
}

async function compareReplay(binary, root) {
  const file = path.join(root, "checkpoint.sqlite");
  const rows = [[first.length, key(first), first], [first.length + second.length, key(second), second]];
  const generation = await usePersistence(file, async (store, db) => {
    db.run("CREATE TABLE originals (id INTEGER PRIMARY KEY, offset INTEGER, content_key TEXT, raw BLOB)");
    await store.initialize(db);
    return store.generation;
  });
  for (const [index, row] of rows.entries()) {
    await usePersistence(file, (store, db) => {
      const sql = "INSERT INTO originals VALUES (?, ?, ?, ?)";
      const bindings = [[index + 1, ...row]];
      db.run("BEGIN").run(sql, bindings[0]).run("UPDATE morrow_storage SET sequence=? WHERE id=1", [store.sequence + 1]);
      store.append([{ sql, bindings }]);
      db.run("COMMIT"); store.committed();
    });
    if (index === 0) fs.renameSync(`${file}.journal`, `${file}.journal.pending`);
  }
  const checkpoint = fs.readFileSync(file);
  const sealed = fs.readFileSync(`${file}.journal.pending`);
  const active = fs.readFileSync(`${file}.journal`);
  const corrupt = Buffer.from(active);
  corrupt[corrupt.length - 1] ^= 1;
  await usePersistence(file, (store, db) => store.checkpoint(db));
  const compacted = fs.readFileSync(file);
  const other = path.join(root, "other-checkpoint.sqlite");
  await usePersistence(other, (store, db) => store.initialize(db));
  const wrongGeneration = fs.readFileSync(other);
  for (const [label, saved, pending, journal, repaired, sequence] of [
    ["active-tail", checkpoint, sealed, Buffer.concat([active, active.subarray(0, 83)]), active, 0],
    ["already-checkpointed", compacted, sealed, active, active, 2],
    ["sealed-tail", checkpoint, sealed.subarray(0, -1), active, null, 0],
    ["checksum", checkpoint, sealed, corrupt, null, 0],
    ["sequence-gap", checkpoint, Buffer.alloc(0), active, null, 0],
    ["generation", wrongGeneration, sealed, active, null, 0],
  ]) {
    for (const engine of ["node", "rust"]) {
      const dir = path.join(root, `${engine}-${label}`);
      fs.mkdirSync(dir);
      const profile = path.join(dir, "mail.sqlite");
      fs.writeFileSync(profile, saved);
      fs.writeFileSync(`${profile}.journal.pending`, pending);
      fs.writeFileSync(`${profile}.journal`, journal);
      const recover = engine === "node" ? () => usePersistence(profile, (store, db) => ({
        transactions: store.transactions, sequence: store.sequence,
        originals: db.raw.prepare("SELECT offset, content_key, raw FROM originals ORDER BY id").raw().all()
          .map(([offset, contentKey, raw]) => [offset, contentKey, bytes(raw)]),
      })) : async () => {
        const result = child(binary, ["replay", profile, generation, String(sequence)]);
        assert.equal(result.status, 0, result.stderr);
        return JSON.parse(result.stdout);
      };
      if (repaired) {
        assert.deepEqual(await recover(), { transactions: 2 - sequence, sequence: 2, originals: rows.map(([offset, k, raw]) => [offset, k, bytes(raw)]) });
      } else {
        await assert.rejects(recover, /incomplete sealed mail journal|journal (?:payload )?checksum mismatch|transaction gap|generation or sequence mismatch/i);
      }
      assert.deepEqual(fs.readFileSync(profile), saved);
      assert.deepEqual(fs.readFileSync(`${profile}.journal.pending`), pending);
      assert.deepEqual(fs.readFileSync(`${profile}.journal`), repaired || journal);
    }
  }
}

function verifyRustIpcAndRuntime() {
  const mboxManifest = path.join(rustDir, "mbox-archive", "Cargo.toml");
  const testRes = child("cargo", ["test", "--locked", "--manifest-path", mboxManifest, "--target-dir", targetDir]);
  assert.equal(testRes.status, 0, testRes.stdout + testRes.stderr);
  const clippyRes = child("cargo", ["clippy", "--locked", "--manifest-path", mboxManifest, "--target-dir", targetDir, "--all-targets", "--", "-D", "warnings"]);
  assert.equal(clippyRes.status, 0, clippyRes.stdout + clippyRes.stderr);
  const runtimeCheck = child("cargo", ["check", "--locked", "--manifest-path", path.join(rustDir, "desktop-runtime", "Cargo.toml"), "--target-dir", targetDir]);
  assert.equal(runtimeCheck.status, 0, runtimeCheck.stdout + runtimeCheck.stderr);
}

async function main() {
  const binary = build("mbox-archive", "parity", ["--example", "parity"]);
  const framer = build("mboxrd-frame", "morrow-mboxrd-frame", ["--bin", "morrow-mboxrd-frame"]);
  const eml = build("eml-header", "morrow-eml-header", ["--bin", "morrow-eml-header"]);
  const probe = request => {
    const result = child(binary, [framer, eml], JSON.stringify(request));
    assert.equal(result.status, 0, result.stderr);
    return JSON.parse(result.stdout);
  };
  for (const [i, item] of probes.entries()) {
    assert.deepEqual(probe(item.request), item.expected, `mbox-archive probe ${i + 1} (${item.request.op})`);
  }
  const root = fs.mkdtempSync(path.join(tmpdir(), "morrow-rust-mbox-archive-"));
  try {
    await compareReplay(binary, root);
    verifyRustIpcAndRuntime();
    console.log(`rust-mbox-archive-ok: ${probes.length} parity probes, journal replay, and 13-channel IPC spoke`);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });

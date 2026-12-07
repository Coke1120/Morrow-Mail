"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const { tmpdir } = require("node:os");
const path = require("node:path");
const { ARCHIVE_ID, TRASH_ID, createLocalStore, parseArchive } = require("../host/mail/local-folders");
const { createImporter, stamp } = require("../host/mail/mbox-import");
const { review, save } = require("../host/mail/mbox-export");
const { entries, metadata, LIMITS } = require("../host/mail/mbox-reader");
const { startScanner, MAX_CHUNK } = require("../host/mail/mbox-rust");
const { readEml } = require("../host/mail/eml-source");
const { Persistence } = require("../host/mail/persistence");

const rustDir = path.resolve(__dirname, "../rust");
const bytes = buffer => Array.from(buffer);
const sha = buffer => createHash("sha256").update(buffer).digest("hex");
const key = buffer => `mbox-v1:${sha(buffer)}`;
const envelope = Buffer.from("From sender Thu Jan  1 00:00:00 1970\r\n");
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
    "--target-dir", path.join(rustDir, "mbox-archive", "target"), "--message-format=json", ...args]);
  const events = result.stdout.trim().split("\n").filter(Boolean).map(line => JSON.parse(line));
  assert.equal(result.status, 0, result.stderr + events.map(event => event.message?.rendered || "").join(""));
  const artifact = events
    .find(event => event.reason === "compiler-artifact" && event.target.name === name && event.executable);
  assert.ok(artifact, `Missing Cargo executable for ${name}`);
  return artifact.executable;
}

async function readEntries(file, variant, start = 0) {
  const handle = await fs.promises.open(file, "r");
  const found = [];
  try {
    for await (const entry of entries(handle, start, { variant })) found.push({ ...entry, raw: entry.raw && bytes(entry.raw) });
    return { entries: found, error: null };
  } catch (error) {
    return { entries: found, error: error.code };
  } finally {
    await handle.close();
  }
}

async function compareReader(probe, scannerBin, root, archive) {
  const file = path.join(root, "reader-fixture");
  const initialRead = await readEntries(archive, "mboxrd");
  assert.deepEqual(initialRead.entries.map(entry => Buffer.from(entry.raw)), [first, second]);
  const intact = fs.readFileSync(archive);
  const cases = [
    [intact, "mboxrd", 0, 2], [intact, "mboxo", 0, 2], [intact, "mboxrd", initialRead.entries[0].end, 1],
    [Buffer.alloc(0), "mboxrd", 0, 0], [second, "mboxrd", 0, 0, "mbox_format"],
    [Buffer.concat([envelope, Buffer.from("Subject: EOF\r\n\r\nunterminated\r")]), "mboxrd", 0, 1],
    [Buffer.concat([envelope, Buffer.from("Malformed\n\nBody\n")]), "mboxrd", 0, 1],
    [Buffer.concat([intact, envelope, Buffer.from("Broken\n\n")]), "mboxrd", 0, 1, "mbox_ambiguous"],
    [Buffer.concat([envelope, Buffer.from("Content-Length\u00a0: 0\n\n", "latin1")]), "mboxrd", 0, 0, "mbox_variant"],
    [Buffer.concat([envelope, Buffer.from("Subject: long\n\n"), Buffer.alloc(LIMITS.line, 65), Buffer.from("\r\n")]), "mboxrd", 0, 0, "mbox_line"],
    [Buffer.concat([envelope, Buffer.from("Subject: long\nX: "), Buffer.alloc(LIMITS.headers - 4, 65), Buffer.from("\n\n")]), "mboxrd", 0, 0, "mbox_headers"],
  ];
  const scanner = startScanner(scannerBin);
  try {
    for (const [raw, variant, start, count, error = null] of cases) {
      fs.writeFileSync(file, raw);
      const expected = await readEntries(file, variant, start);
      assert.equal(expected.error, error);
      assert.equal(expected.entries.length, count);
      const offsets = [];
      for (let at = start; at < raw.length; at += MAX_CHUNK) {
        offsets.push(...await scanner.newlines(raw.subarray(at, at + MAX_CHUNK), at));
      }
      assert.deepEqual(probe({ op: "entries", raw: bytes(raw), offsets, start, variant }), expected);
    }
  } finally {
    scanner.close();
  }
}

async function compareExport(probe, root) {
  const store = createLocalStore(path.join(root, "export.sqlite"));
  const selectOriginal = async (raw, subject) => {
    const parsed = await parseArchive(raw);
    if (subject !== undefined) parsed.info.subject = subject;
    return { id: store.save(sha(raw), ARCHIVE_ID, parsed).message_id, folderId: ARCHIVE_ID };
  };
  const archive = path.join(root, "exported.mbox");
  try {
    const sources = [await selectOriginal(first, "\ufeff / 登記 📬 \u200f " + "𠮷".repeat(56)), await selectOriginal(second, "\u0000")];
    const originals = sources.map(({ id }) => store.originalMetadata(id));
    const request = { op: "export", sources, originals };
    const expected = review(store, sources);
    const actual = probe(request);
    const { items, ...rest } = actual;
    assert.deepEqual({ ...rest, items: items.map(({ rawSha, folderId, ...item }) => item) },
      { items: expected.items, totalBytes: expected.totalBytes, proof: expected.proof });
    const proofItems = expected.items.map(({ id, from, subject, date, filename, size }, index) => ({
      id, folderId: sources[index].folderId, from, subject, date, filename, size, rawSha: sha([first, second][index]),
    }));
    assert.equal(actual.proof, sha(JSON.stringify(proofItems)));
    assert.equal(expected.overLimit, false);
    assert.deepEqual(await save(store, sources, expected.proof, async () => archive), { saved: true, count: 2 });
    const framed = [first, second].map((raw, index) => Buffer.from(probe({ ...request, proof: expected.proof,
      frame: { index, latest: originals[index], raw: bytes(raw) } })));
    assert.deepEqual(Buffer.concat(framed), fs.readFileSync(archive));
    const verify = (await readEntries(archive, "mboxrd")).entries.map(entry => ({ raw: entry.raw, flags_clear: !entry.failure }));
    const authorized = { ...request, proof: expected.proof };
    assert.equal(probe({ ...authorized, verify }), true);
    assert.deepEqual(probe({ ...authorized, verify: verify.slice(0, 1) }), { error: "Unsupported(1)" });
    assert.deepEqual(probe({ ...authorized, verify: [...verify, verify[0]] }), { error: "Unsupported(2)" });

    const against = path.join(root, "existing.mbox");
    await assert.rejects(save(store, sources, expected.proof, async () => {
      fs.writeFileSync(against, "existing bytes");
      return against;
    }), /already exists/);
    assert.equal(fs.readFileSync(against, "utf8"), "existing bytes");
    assert.deepEqual(await save(store, sources, expected.proof, async () => null), { cancelled: true });
    await assert.rejects(save(store, sources, "stale", () => assert.fail("picker called before proof check")), /changed/);
    assert.deepEqual(probe({ ...request, proof: "stale" }), { error: "ReviewChanged" });
    const changing = { ...store, originalMetadata(id) { return { ...store.originalMetadata(id), subject: "changed in picker" }; } };
    let afterPick = false;
    const changingDuringPick = { ...store, originalMetadata: id => (afterPick ? changing : store).originalMetadata(id) };
    await assert.rejects(save(changingDuringPick, sources, expected.proof, async () => { afterPick = true; return against; }), /changed/);
    assert.deepEqual(probe({ ...request, proof: expected.proof, originals: sources.map(({ id }) => changing.originalMetadata(id)) }),
      { error: "ReviewChanged" });

    for (const [selection, observed, problem, nodeError] of [
      [[], [], "Selection", /1–50/],
      [[sources[0], sources[0]], [originals[0], originals[0]], "Originals", /different messages/],
      [[{ ...sources[0], folderId: TRASH_ID }], [originals[0]], "Unavailable", /unavailable/],
      [[sources[0]], [{ ...originals[0], size: LIMITS.message + 1 }], "Limit", /32 MiB/],
    ]) {
      const archiveView = { originalMetadata: id => observed[selection.findIndex(source => source.id === id)] };
      assert.throws(() => review(archiveView, selection), nodeError);
      assert.deepEqual(probe({ op: "export", sources: selection, originals: observed }), { error: problem });
    }
    const bad = path.join(root, "unsaved.mbox");
    for (const raw of [Buffer.from("Subject: Missing LF\n\nbody"), Buffer.from("X-Mozilla-Status: 0400\r\nSubject: partial\r\n\r\nbody\r\n")]) {
      const source = await selectOriginal(raw);
      const latest = store.originalMetadata(source.id);
      const input = { op: "export", sources: [source], originals: [latest], proof: review(store, [source]).proof };
      await assert.rejects(save(store, [source], input.proof, async () => bad), /cannot round-trip/);
      assert.equal(fs.existsSync(bad), false);
      const framed = probe({ ...input, frame: { index: 0, latest, raw: bytes(raw) } });
      if (raw.at(-1) === 10) {
        const staged = path.join(root, "verify-stage");
        fs.writeFileSync(staged, Buffer.from(framed));
        const { entries: parsed, error } = await readEntries(staged, "mboxrd");
        assert.equal(error, null);
        assert.equal(metadata(Buffer.from(parsed[0].raw)).partial, true);
        assert.deepEqual(probe({ ...input, verify: [{ raw: parsed[0].raw, flags_clear: false }] }), { error: "Unsupported(0)" });
      } else {
        assert.deepEqual(framed, { error: "Unsupported(0)" });
      }
    }
    return archive;
  } finally {
    store.close();
  }
}

async function compareEml(probe, root) {
  const file = path.join(root, "recognize.eml");
  const exactHeader = Buffer.concat([Buffer.from("Subject: "), Buffer.alloc(LIMITS.headers - 11, 0x61), Buffer.from("\r\n")]);
  const cases = [[first, true], [Buffer.from("Subject: folded\r\n \tvalue\r\n"), true],
    [Buffer.from("Subject: mixed\n\r\nbody\0"), true], [Buffer.alloc(0), false],
    [Buffer.from("Subject: LF-only\n"), false], [Buffer.from("X-Unknown: x\r\n\r\n"), false],
    [Buffer.from("Subject: NUL\r\n \0fold\r\n\r\n"), false], [Buffer.from(" Subject: invalid\r\n\r\n"), false],
    [Buffer.from("Subject: bare CR\rvalue\r\n\r\n"), false], [exactHeader, true],
    [Buffer.concat([exactHeader, Buffer.from("\r\n")]), false],
    [Buffer.concat([Buffer.from("Subject: body\r\n\r\n"), Buffer.alloc(LIMITS.headers, 0xff)]), true]];
  const compare = async (raw, error) => {
    const stat = fs.lstatSync(file), selected = stamp(stat);
    const sourceStamp = error === "EmlChanged" ? "stale" : selected;
    const result = await readEml({ source: file, size: stat.size, sourceStamp }, LIMITS, stamp, () => {}, new AbortController().signal);
    const actual = probe({ op: "eml", size: stat.size, selected: sourceStamp, observed: selected, raw: bytes(raw) });
    if (error) {
      assert.match(result.failure, { EmlInvalid: /Invalid or incomplete/, EmlTooLarge: /32 MiB/, EmlChanged: /changed/ }[error]);
      assert.deepEqual(actual, { error });
    } else {
      assert.deepEqual(result.raw, raw);
      assert.deepEqual(actual, { key: key(raw), size: raw.length });
    }
  };
  for (const [raw, valid] of cases) {
    fs.writeFileSync(file, raw);
    await compare(raw, valid ? null : "EmlInvalid");
  }
  await compare(Buffer.alloc(0), "EmlChanged");
  fs.truncateSync(file, LIMITS.message + 1);
  await compare(Buffer.alloc(0), "EmlTooLarge");
}

async function compareImport(probe, root, inbox) {
  const database = path.join(root, "import.sqlite");
  const empty = path.join(root, "empty");
  const index = path.join(root, "Inbox.MSF");
  const eml = path.join(root, "Duplicate.EML");
  const emptyEml = path.join(root, "empty.eml");
  for (const [file, raw] of [[empty, ""], [index, ""], [eml, first], [emptyEml, ""]]) fs.writeFileSync(file, raw);
  let store = createLocalStore(database);
  let importer = createImporter({ store, hooks: { afterCommit: ({ job }) => { importer.cancel(job.id); } } });
  const reopen = async (hooks = {}) => {
    await importer.stop();
    store.close();
    store = createLocalStore(database);
    importer = createImporter({ store, hooks });
  };
  const saved = id => store.importJobs().read(id);
  const fileState = ({ size, offset, snapshot, processed }) => ({ size, offset, staged: !!snapshot, processed: !!processed });
  const progress = (id, expectedNext, patch = {}) => {
    const job = importer.status(id);
    const { format, files } = saved(id);
    const state = probe({ op: "progress", format, files: files.map(fileState), ...patch });
    assert.deepEqual([state.totalBytes, state.consumedBytes, state.next], [job.totalBytes, job.consumedBytes, expectedNext]);
    return state;
  };
  try {
    for (const [paths, format, problem, nodeError] of [
      [[], "mbox", "Files", "mbox_files"], [Array(21).fill(inbox), "mbox", "Files", "mbox_files"],
      [[index], "mbox", "Format", "mbox_format"], [[empty], "eml", "Format", "mbox_format"],
      [[root], "mbox", "Format", "mbox_format"], [[path.join(root, "missing")], "mbox", "Read", "mbox_read"],
      [[inbox, empty, inbox], "mbox"], [[eml, eml], "eml"],
    ]) {
      const candidates = paths.map(file => {
        const stat = fs.lstatSync(file, { throwIfNoEntry: false });
        return { path: file, observed: stat ? (stat.isFile() ? { regular: stat.size } : "other") : "unavailable" };
      });
      const actual = probe({ op: "select", format, candidates });
      if (problem) {
        await assert.rejects(importer.select(paths, format), { code: nodeError });
        assert.deepEqual(actual, { error: problem });
      } else {
        const job = await importer.select(paths, format);
        assert.deepEqual(actual.map(([file, size]) => [path.basename(file), size]), job.files.map(file => [file.name, file.size]));
      }
    }

    const job = await importer.select([empty, inbox]);
    assert.equal(progress(job.id, ["StageSnapshot", "StageSnapshot"]).snapshotBytesNeeded, job.space.required);
    const target = { op: "target", format: "mbox", destination: ARCHIVE_ID };
    assert.throws(() => importer.start(job.id, { destination: ARCHIVE_ID, variant: "mboxcl" }), { code: "mbox_variant" });
    assert.deepEqual(probe({ ...target, variant: "mboxcl" }), { error: "Variant" });
    const started = importer.start(job.id, { destination: ARCHIVE_ID, variant: "mboxrd" });
    assert.deepEqual(probe({ ...target, variant: "mboxrd" }), [started.destination, started.variant]);
    await importer.idle();
    const paused = importer.status(job.id);
    assert.deepEqual([paused.status, paused.imported], ["cancelled", 1]);
    const last = saved(job.id);
    const consumed = paused.consumedBytes;
    const files = last.files.map(fileState);
    progress(job.id, ["Done", "VerifySnapshot"], { files: [files[0], { ...files[1], offset: 0 }], commit: [1, 0, consumed] });
    assert.deepEqual(store.raw(store.receipt(key(first), ARCHIVE_ID).message_id), first);
    const snapshot = path.join(importer.root, job.id, "1.mbox");
    const intact = fs.readFileSync(snapshot);
    // Simulate a saved active job from before the explicit format field.
    delete last.format;
    last.status = "importing";
    store.importJobs().write(last);
    await reopen();
    assert.equal(importer.status(job.id).status, "interrupted");
    assert.throws(() => importer.start(job.id, { destination: TRASH_ID }), { code: "mbox_frozen" });
    assert.deepEqual(probe({ ...target, saved: [ARCHIVE_ID, "mboxrd"], destination: TRASH_ID }), { error: "Frozen" });
    const resume = raw => {
      const liveStamp = stamp(fs.lstatSync(snapshot));
      return probe({ op: "resume", file: files[1], sha: last.files[1].snapshot.sha,
        evidence: { size: raw.length, sha: sha(raw), before: liveStamp, after: liveStamp }, recheck: liveStamp });
    };
    const changed = Buffer.from(intact);
    changed[changed.length - 2] ^= 1;
    fs.writeFileSync(snapshot, changed);
    assert.deepEqual(resume(changed), { error: "Snapshot" });
    importer.start(job.id); await importer.idle();
    assert.equal(importer.status(job.id).status, "failed");
    assert.deepEqual([importer.status(job.id).consumedBytes, store.list().total], [consumed, 1]);
    assert.deepEqual(fs.readFileSync(snapshot), changed);
    fs.writeFileSync(`${snapshot}.restored`, intact);
    fs.renameSync(`${snapshot}.restored`, snapshot);
    assert.notEqual(stamp(fs.lstatSync(snapshot)), last.files[1].snapshot.stamp);
    assert.equal(resume(intact), consumed);
    importer.start(job.id); await importer.idle();
    assert.equal(importer.status(job.id).status, "completed");
    progress(job.id, ["Done", "Done"]);
    assert.deepEqual(store.raw(store.receipt(key(second), ARCHIVE_ID).message_id), second);
    assert.deepEqual(fs.readFileSync(inbox), intact);

    await reopen({ afterCommit: ({ job }) => { importer.cancel(job.id); } });
    const emlJob = await importer.select([emptyEml, eml], "eml");
    importer.start(emlJob.id, { destination: ARCHIVE_ID }); await importer.idle();
    assert.deepEqual([importer.status(emlJob.id).failed, importer.status(emlJob.id).status], [1, "cancelled"]);
    const emlFiles = saved(emlJob.id).files.map(fileState);
    progress(emlJob.id, ["Done", "ReadEml"], { files: [{ ...emlFiles[0], processed: false }, emlFiles[1]], commit: [0, 0, 0] });
    await reopen();
    importer.start(emlJob.id); await importer.idle();
    const finished = importer.status(emlJob.id);
    assert.deepEqual([finished.failed, finished.skipped, finished.imported, finished.status], [1, 1, 0, "completed_with_errors"]);
    progress(emlJob.id, ["Done", "Done"]);
    assert.deepEqual(fs.readFileSync(eml), first);
    assert.equal(store.list().total, 2);
  } finally {
    await importer.stop();
    store.close();
  }
}

async function usePersistence(file, work) {
  let db;
  const store = new Persistence(file, { startup: true });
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
  await usePersistence(file, store => store.checkpoint());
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
          .map(([offset, key, raw]) => [offset, key, bytes(raw)]),
      })) : async () => {
        const result = child(binary, ["replay", profile, generation, String(sequence)]);
        assert.equal(result.status, 0, result.stderr);
        return JSON.parse(result.stdout);
      };
      if (repaired) {
        assert.deepEqual(await recover(), { transactions: 2 - sequence, sequence: 2, originals: rows.map(([offset, key, raw]) => [offset, key, bytes(raw)]) });
      } else {
        await assert.rejects(recover, /incomplete sealed mail journal|journal (?:payload )?checksum mismatch|transaction gap|generation or sequence mismatch/i);
      }
      assert.deepEqual(fs.readFileSync(profile), saved);
      assert.deepEqual(fs.readFileSync(`${profile}.journal.pending`), pending);
      assert.deepEqual(fs.readFileSync(`${profile}.journal`), repaired || journal);
    }
  }
}

async function compareLocalArchiveParity(probe, root) {
  const dir = path.join(root, "local-archive-parity");
  fs.mkdirSync(dir, { recursive: true });
  const dbPath = path.join(dir, "local-folders.sqlite");
  const rawMessage = Buffer.from("From: sender@example.invalid\nSubject: Exportable\n\nFrom body line\n>>From double quote\n");
  const mboxFile = path.join(dir, "fixture.mbox");
  fs.writeFileSync(mboxFile, Buffer.concat([envelope, rawMessage]));

  const store = createLocalStore(dbPath);
  const importer = createImporter({ store });
  try {
    const picked = await importer.select([mboxFile], "mbox");
    const folder = store.manageFolder({ action: "create", name: "Parity Folder" });
    importer.start(picked.id, { destination: folder.id, variant: "mboxrd" });
    await importer.idle();
    const done = importer.status(picked.id);
    assert.equal(done.status, "completed");
    assert.equal(done.imported, 1);

    const listed = store.list({ folderId: folder.id });
    assert.equal(listed.total, 1);
    const msgId = listed.emails[0].id;
    store.update(msgId, { folderId: ARCHIVE_ID });

    const reviewed = review(store, [{ id: msgId, folderId: ARCHIVE_ID }]);
    const nodeOut = path.join(dir, "node-export.mbox");
    const saved = await save(store, [{ id: msgId, folderId: ARCHIVE_ID }], reviewed.proof, async () => nodeOut);
    assert.equal(saved.saved, true);
    const nodeMboxBytes = fs.readFileSync(nodeOut);
    const orig = store.originalMetadata(msgId);
    const rustReview = probe({
      op: "export",
      sources: [{ id: msgId, folderId: ARCHIVE_ID }],
      originals: [orig],
    });
    assert.equal(rustReview.proof, reviewed.proof);
    const rustFramed = probe({
      op: "export",
      sources: [{ id: msgId, folderId: ARCHIVE_ID }],
      originals: [orig],
      proof: reviewed.proof,
      frame: { index: 0, latest: orig, raw: bytes(store.raw(msgId)) },
    });
    assert.ok(Array.isArray(rustFramed), `Unexpected export frame reply: ${JSON.stringify(rustFramed)}`);
    assert.equal(sha(Buffer.from(rustFramed)), sha(nodeMboxBytes));

    await importer.discard(picked.id);
    assert.equal(importer.status(picked.id).status, "discarded");
  } finally {
    await importer.stop();
    store.close();
  }
}

function verifyRustIpcAndRuntime() {
  const mboxManifest = path.join(rustDir, "mbox-archive", "Cargo.toml");
  const targetDir = path.join(rustDir, "mbox-archive", "target");
  const testRes = child("cargo", ["test", "--locked", "--manifest-path", mboxManifest, "--target-dir", targetDir]);
  assert.equal(testRes.status, 0, testRes.stdout + testRes.stderr);
  const clippyRes = child("cargo", ["clippy", "--locked", "--manifest-path", mboxManifest, "--target-dir", targetDir, "--all-targets", "--", "-D", "warnings"]);
  assert.equal(clippyRes.status, 0, clippyRes.stdout + clippyRes.stderr);
  const runtimeCheck = child("cargo", ["check", "--locked", "--manifest-path", path.join(rustDir, "desktop-runtime", "Cargo.toml"), "--target-dir", targetDir]);
  assert.equal(runtimeCheck.status, 0, runtimeCheck.stdout + runtimeCheck.stderr);
}

async function main() {
  // The host reference takes its JavaScript branches. The Rust fixture invokes the built helpers explicitly.
  for (const name of ["MORROW_MBOX_SCAN", "MORROW_RUST_MBOXRD_FRAME", "MORROW_RUST_EML_HEADER", "MORROW_RUST_MIME_DECODE"]) process.env[name] = "";
  const binary = build("mbox-archive", "parity", ["--example", "parity"]);
  const scanner = build("mbox-scan", "morrow-mbox-scan", ["--bin", "morrow-mbox-scan"]);
  const framer = build("mboxrd-frame", "morrow-mboxrd-frame", ["--bin", "morrow-mboxrd-frame"]);
  const eml = build("eml-header", "morrow-eml-header", ["--bin", "morrow-eml-header"]);
  const probe = request => {
    const result = child(binary, [framer, eml], JSON.stringify(request));
    assert.equal(result.status, 0, result.stderr);
    return JSON.parse(result.stdout);
  };
  const root = fs.mkdtempSync(path.join(tmpdir(), "morrow-rust-mbox-archive-"));
  try {
    const archive = await compareExport(probe, root);
    await compareReader(probe, scanner, root, archive);
    await compareEml(probe, root);
    await compareImport(probe, root, archive);
    await compareReplay(binary, root);
    await compareLocalArchiveParity(probe, root);
    verifyRustIpcAndRuntime();
    console.log("rust-mbox-archive-ok: export, MBOX reader, EML bytes, import resume, journal replay, and 13-channel IPC spoke");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });

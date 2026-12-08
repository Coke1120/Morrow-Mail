"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const Database = require("./fixtures/rust-parity/sqlite-db");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { Persistence } = require("./fixtures/rust-parity/morrowj1");
const {
  SEARCH_DOCS,
  SEARCH_PHRASES,
  matchesToMe,
  firstDraftTo,
  seedMailSearchDb,
} = require("./fixtures/rust-parity/mail-search-seeder");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const ftsFixture = loadParityFixture("sqlite-fts.json.gz");

const ROWS = 10_000;

function run(command, args, options = {}) {
  const result = spawnSync(command, args, { encoding: "utf8", timeout: 120_000, ...options });
  assert.ifError(result.error);
  return result;
}
function success(result) {
  assert.equal(result.status, 0, result.stderr);
  return result.stdout;
}
function binary() {
  const manifest = path.resolve(__dirname, "../rust/sqlite-fts/Cargo.toml");
  const output = success(spawnCargo([
    "build", "--release", "--locked", "--manifest-path", manifest, "--example", "parity", "--message-format=json",
  ], { encoding: "utf8", timeout: 120_000 }));
  const artifact = output.trim().split("\n").map(JSON.parse)
    .find(event => event.reason === "compiler-artifact" && event.target.name === "parity" && event.executable);
  assert.ok(artifact, "Cargo did not report the parity executable");
  return artifact.executable;
}

function ftsNode() {
  const raw = new Database(":memory:");
  try {
    raw.exec("CREATE VIRTUAL TABLE docs USING fts5(body)");
    const insert = raw.prepare("INSERT INTO docs(body) VALUES (?)");
    for (const doc of SEARCH_DOCS) insert.run(doc);
    const match = raw.prepare("SELECT rowid FROM docs WHERE docs MATCH ? ORDER BY rowid").pluck();
    return SEARCH_PHRASES.map(text => {
      if (text.includes("\0")) return null;
      const phrase = '"' + text.replaceAll('"', '""') + '"';
      return { phrase, ids: match.all(phrase) };
    });
  } finally { raw.close(); }
}

async function searchParity(file, rust) {
  const actual = JSON.parse(success(run(rust, ["search", file], { input: JSON.stringify(ftsFixture.searchInput) })));
  const exp = ftsFixture.expectedOutput;
  assert.deepEqual(actual.terms, exp.terms);
  const fts = ftsNode();
  assert.deepEqual(fts[0].ids, [1, 3, 7], "a quoted literal cannot inject FTS operators");
  assert.deepEqual(actual.fts, fts);
  assert.deepEqual(actual.fts, exp.fts);

  const raw = new Database(file, { readonly: true });
  try {
    const indexed = raw.prepare("SELECT term FROM message_fts WHERE message_id = ? AND field = 'subject' ORDER BY term")
      .pluck().all("fixture-2");
    assert.equal(actual.index.length, 4000);
    assert.deepEqual(actual.index.sort(), indexed);
    raw.function("morrow_to_me", matchesToMe);
    raw.function("morrow_first_draft_to", firstDraftTo);
    for (const [index, result] of actual.results.entries()) {
      const searchCase = ftsFixture.searchInput.searches[index];
      const ids = Array.isArray(result) ? result : raw.prepare(result.sql).pluck().all(result.bindings);
      if (searchCase.sortBy === "sender" && Array.isArray(result) && ids.length > 0) {
        const dir = searchCase.sortDirection === "asc" ? "ASC" : "DESC";
        const expectedZeroOverflow = raw.prepare(
          `SELECT m.id FROM messages m
           WHERE m.id IN (SELECT message_id FROM message_fts WHERE term >= 'cafe' AND term < 'caff')
           ORDER BY COALESCE(NULLIF(m.from_addr, ''), '') COLLATE NOCASE ${dir}, m.id COLLATE BINARY ${dir}
           LIMIT ?`,
        ).pluck().all(Math.min(100, Math.max(1, Math.trunc(searchCase.limit || 100))));
        assert.deepEqual(ids, expectedZeroOverflow, JSON.stringify(searchCase));
        continue;
      }
      const expectedEntry = exp.results[index];
      const expectedIds = Array.isArray(expectedEntry)
        ? expectedEntry
        : raw.prepare(expectedEntry.sql).pluck().all(expectedEntry.bindings);
      assert.deepEqual(ids, expectedIds, JSON.stringify(searchCase));
    }
    assert.equal(actual.results.length, exp.results.length);
  } finally { raw.close(); }
  console.log(`search parity on ${ROWS} rows, ${ftsFixture.searchInput.searches.length} queries passed (${actual.milliseconds.toFixed(1)} ms).`);
}

async function usePersistence(file, fn) {
  const store = new Persistence(file);
  let database;
  try {
    database = await store.open();
    return fn(store, database);
  } finally {
    database?.close();
    await store.close();
  }
}

async function journalParity(root, rust) {
  const file = path.join(root, "journal.sqlite");
  const journal = file + ".journal";
  const raw = new Database(file);
  raw.exec("CREATE TABLE morrow_storage(id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);"
    + "INSERT INTO morrow_storage VALUES (1, 'fts-fixture', 0); CREATE TABLE fixture(id INTEGER PRIMARY KEY)");
  raw.close();
  const insert = "INSERT INTO fixture VALUES (?)";
  await usePersistence(file, (store, database) => {
    database.run("BEGIN");
    database.run(insert, [1]);
    database.run("UPDATE morrow_storage SET sequence = 1");
    store.append([{ sql: insert, bindings: [[1]] }]);
    database.run("COMMIT");
    store.committed();
  });
  const frame = fs.readFileSync(journal);
  const checkpoint = fs.readFileSync(file);
  const snapshot = (store, database) => ({
    sequence: store.sequence, rows: database.raw.prepare("SELECT id FROM fixture ORDER BY id").pluck().all(),
  });
  const expected = { sequence: 1, rows: [1] };
  for (const engine of ["node", "rust"]) {
    for (const cut of [24, 83]) {
      fs.writeFileSync(journal, Buffer.concat([frame, frame.subarray(0, cut)]));
      const recovered = engine === "node" ? await usePersistence(file, snapshot)
        : JSON.parse(success(run(rust, ["replay", file])));
      assert.deepEqual(recovered, expected);
      assert.deepEqual(fs.readFileSync(journal), frame, `${engine} repairs an incomplete terminal frame`);
    }
    const corrupt = Buffer.concat([frame, frame]);
    corrupt[corrupt.length - 1] ^= 1;
    fs.writeFileSync(journal, corrupt);
    if (engine === "node") await assert.rejects(usePersistence(file, snapshot), /checksum/i);
    else {
      const refused = run(rust, ["replay", file]);
      assert.notEqual(refused.status, 0);
      assert.match(refused.stderr, /checksum/i);
    }
    assert.deepEqual(fs.readFileSync(journal), corrupt, `${engine} preserves complete corruption`);
  }
  fs.writeFileSync(journal, frame);
  assert.deepEqual(JSON.parse(success(run(rust, ["rollback", file]))), expected);
  assert.deepEqual(fs.readFileSync(journal), frame, "failed Rust transaction appends no journal frame");
  assert.deepEqual(await usePersistence(file, snapshot), expected, "Node reopens the acknowledged row only");
  assert.deepEqual(fs.readFileSync(file), checkpoint);
  console.log("MORROWJ1 parity: truncated headers/payloads, corrupt complete tail, rollback and reopen");
}

async function main() {
  const rust = binary();
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-sqlite-fts-"));
  try {
    const file = path.join(root, "mail.sqlite");
    seedMailSearchDb(file, ROWS, { includeIndexSampleRow2: true });
    await searchParity(file, rust);
    await journalParity(root, rust);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });

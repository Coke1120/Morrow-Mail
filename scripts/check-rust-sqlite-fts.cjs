"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const Database = require("better-sqlite3");
const db = require("../host/mail/db");
const { dateBounds } = require("../host/mail/search-date-range");
const { Persistence } = require("../host/mail/persistence");
const { firstDraftTo } = require("../host/mail/list-filter");
const { matches } = require("../host/mail/to-me");

const ROWS = 10_000;
const ACCOUNT = "fixture'account";
const JULY = "2026-07-01T00:00:00Z";
const AUGUST = "2026-08-01T00:00:00Z";
const FORMS = [
  'Ｃafé 東京タワー 한글 ＭＡＩＬ αΣ ΑΣΑ 𠮷野家 e\u0301',
  'NOT OR NEAR("a") a* b:c %_ café CAFÉ 😺',
  '𠮷'.repeat(40) + ' ' + '𠮷'.repeat(41) + ' ' + 'x'.repeat(81),
  '서울 카페 東京 ㍿ Ⅻ ① ² \u034f𐐀 𑽂 \u{2EBF0}',
  'i İ I ı a\u0903b a\u20DDb \u{10fffd}',
];
const PHRASES = ['a "b"', 'OR', 'a*b', 'body:東京', '-café', '(a+ b)', '"', '', 'x\0OR y'];
const INDEX_SAMPLE = Array.from({ length: 4001 }, (_, i) => `郵件${i}`).join(" ");
const DOCS = ['a b', 'a bait b', 'a:b', 'body 東京', 'café OR', '東京タワー', '"a" "b"', "x y"];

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
  const output = success(run("cargo", [
    "build", "--release", "--locked", "--manifest-path", manifest, "--example", "parity", "--message-format=json",
  ]));
  const artifact = output.trim().split("\n").map(JSON.parse)
    .find(event => event.reason === "compiler-artifact" && event.target.name === "parity" && event.executable);
  assert.ok(artifact, "Cargo did not report the parity executable");
  return artifact.executable;
}

function seed() {
  for (const id of [ACCOUNT, "large", "small"]) {
    db.insertAccount({ id, email: "owner@example.invalid", username: "fixture", profile: "custom",
      createdAt: 1, imapHost: "imap.invalid", imapPort: 993, imapTls: true,
      smtpHost: "smtp.invalid", smtpPort: 465, smtpTls: true });
    db.replaceFolders(id, [{ path: "INBOX", name: "Inbox", wellKnown: "inbox" }, { path: "Archive", name: "Archive" }]);
  }
  const message = i => ({
    id: `fixture-${i}`, accountId: i < 2 ? "small" : i < 2400 ? ACCOUNT : "large",
    folderPath: i % 3 ? "INBOX" : "Archive",
    subject: i === 2 ? INDEX_SAMPLE : i % 7 ? "common " + FORMS[i % 4] : "common invoice",
    from: i % 11 ? "common <sender@example.invalid>" : "東京 sender",
    fromDisplayName: i % 13 ? "" : "Display sender",
    textBody: i % 103 ? "common 東京タワー café alpha" : "common rare 東京",
    to: i % 3 ? ["owner@example.invalid"] : ["Zed <another@example.invalid>"],
    bodyComplete: true, uid: i + 1, uidValidity: 1, listSortTs: Math.floor(i / 4),
    date: i % 5 ? JULY : AUGUST, dateSource: i % 17 ? "header" : "unknown",
  });
  for (let start = 0; start < ROWS; start += 500) {
    db.transaction(() => {
      for (let i = start; i < start + 500; i++) db.insertMessage(message(i));
    });
  }
  return message;
}

function ftsNode() {
  const raw = new Database(":memory:");
  try {
    raw.exec("CREATE VIRTUAL TABLE docs USING fts5(body)");
    const insert = raw.prepare("INSERT INTO docs(body) VALUES (?)");
    for (const doc of DOCS) insert.run(doc);
    const match = raw.prepare("SELECT rowid FROM docs WHERE docs MATCH ? ORDER BY rowid").pluck();
    return PHRASES.map(text => {
      if (text.includes("\0")) return null;
      // FTS5 literal grammar, evaluated by the host's SQLite build.
      const phrase = '"' + text.replaceAll('"', '""') + '"';
      return { phrase, ids: match.all(phrase) };
    });
  } finally { raw.close(); }
}

async function searchParity(file, rust) {
  const searches = [
    { query: '東京* "Café" %_' }, { query: "𠮷野" }, { query: "서울 카페" }, { query: "한글" },
    { query: "αΣ" }, { query: 'a* b:c "NEAR" OR' }, { query: "東京タ" }, { query: "?!%" },
    { tokens: ["a' OR 1=1 --", '東京"'] }, { tokens: ["", "z".repeat(81), "cafe", "cafe"] },
    { tokens: Array(16).fill("cafe").concat("never-indexed") },
    { query: "common", accountRequired: true }, { query: "common", accountId: "no-account" },
    { query: "common", accountId: ACCOUNT, dateFrom: "2026-07-01", dateThrough: "2026-07-31", limit: 350 },
    { query: "common", sortBy: "invalid", sortDirection: "asc", timeline: true },
    { query: "common", accountId: ACCOUNT, filterToMe: true },
    { query: "common", sortBy: "recipient", includeDraftTo: true, sortDirection: "asc" },
    ...["date", "subject", "sender", "recipient"].map(sortBy =>
      ({ query: "cafe", sortBy, sortDirection: "asc", limit: 17.9 })),
  ];
  for (const accountId of [undefined, "small", ACCOUNT, "large"]) {
    for (const folderId of [undefined, "INBOX", "Archive", "INBOX' OR 1=1 --"]) {
      for (const query of ["common", "common rare", "東京 common", "cafe 서울"]) {
        searches.push({ query, accountId, folderId, limit: 40 });
      }
    }
  }

  let nodeMs = 0;
  const expected = searches.map(options => {
    const began = performance.now();
    const ids = (options.timeline ? db.timelineSearch(options) : db.searchMessages(options)).map(row => row.id);
    if (!options.filterToMe && !options.includeDraftTo) nodeMs += performance.now() - began;
    return ids;
  });
  assert.equal(expected[6].length, 100, "CJK prefix should hit the limit");
  assert.deepEqual(expected[7], [], "punctuation-only query has no postings");
  assert.equal(expected[14].length, 1001, "timeline uses its existing limit");
  // Check version-sensitive codepoints on the Unicode 15.1 desktop runtime.
  // A newer Node can run the shared cases and uses different Unicode data.
  const terms = process.versions.unicode === "15.1" ? [...FORMS, "ΑΣ\u{1171E}Α x\u{3347A}y"] : FORMS;
  const actual = JSON.parse(success(run(rust, ["search", file], { input: JSON.stringify({
    searches: searches.map(caseOptions => {
      const { from, before } = dateBounds(caseOptions);
      return { ...caseOptions, dateFrom: from, dateBefore: before };
    }),
    terms, phrases: PHRASES, documents: DOCS, index_sample: INDEX_SAMPLE,
  }) })));
  assert.deepEqual(actual.terms, terms.map(db.inspectSearchTokens));
  const fts = ftsNode();
  assert.deepEqual(fts[0].ids, [1, 3, 7], "a quoted literal cannot inject FTS operators");
  assert.deepEqual(actual.fts, fts);

  const raw = new Database(file, { readonly: true });
  try {
    const indexed = raw.prepare("SELECT term FROM message_fts WHERE message_id = ? AND field = 'subject' ORDER BY term")
      .pluck().all("fixture-2");
    assert.equal(actual.index.length, 4000);
    assert.deepEqual(actual.index.sort(), indexed);
    raw.function("morrow_to_me", matches);
    raw.function("morrow_first_draft_to", firstDraftTo);
    for (const [index, result] of actual.results.entries()) {
      const ids = Array.isArray(result) ? result : raw.prepare(result.sql).pluck().all(result.bindings);
      assert.deepEqual(ids, expected[index], JSON.stringify(searches[index]));
    }
    assert.equal(actual.results.length, searches.length);
  } finally { raw.close(); }
  const timed = actual.results.filter(Array.isArray).length;
  const rate = ms => `${ms.toFixed(1)} ms (${Math.round(1000 * timed / ms)} queries/s)`;
  console.log(`search parity on ${ROWS} rows, ${searches.length} queries: ${timed} timed, Node Unicode ${process.versions.unicode} rows ${rate(nodeMs)}, Rust IDs ${rate(actual.milliseconds)}`);
}

async function usePersistence(file, fn) {
  const store = new Persistence(file, { startup: true });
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
  let open = false;
  try {
    const file = path.join(root, "mail.sqlite");
    await db.open(file);
    open = true;
    const message = seed();
    await db.checkpoint();
    const journal = file + ".journal";
    const before = fs.readFileSync(journal);
    assert.throws(() => db.transaction(() => {
      db.insertMessage(message(ROWS));
      db.insertMessage(message(0));
    }), /UNIQUE constraint/);
    assert.deepEqual(fs.readFileSync(journal), before, "failed Node transaction appends no journal frame");
    assert.equal(db.messageById(message(ROWS).id), null);
    await searchParity(file, rust);
    await db.close();
    open = false;
    await journalParity(root, rust);
  } finally {
    if (open) await db.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });

"use strict";

// macOS arm64. Run npm ci with Node 24+, then run this file with Node.
// --smoke uses small fixtures and skips graphical desktop launches.
// --scale 100k runs 100,000-message synthetic heavy-mail workloads (skips desktop launches).
const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { performance } = require("node:perf_hooks");

const root = path.resolve(__dirname, "..");
const digest = bytes => createHash("sha256").update(bytes).digest("hex");
const binary = (crate, name = "morrow-" + crate) => path.join(root, "rust", crate, "target/release", name);
const json = data => Buffer.from(JSON.stringify(data));
const u32 = value => {
  const bytes = Buffer.alloc(4);
  bytes.writeUInt32LE(value);
  return bytes;
};

function run(label, command, args, options = {}) {
  const result = spawnSync(command, args, {
    cwd: root, timeout: 300_000, killSignal: "SIGKILL", maxBuffer: 256 * 1024 ** 2, ...options,
  });
  if (result.error || result.status !== 0) {
    // Child diagnostics and fixture payloads stay out of benchmark logs.
    throw new Error(`${label} failed (${result.error?.code || result.signal || result.status})`);
  }
  return result;
}

const SEARCH_ACCOUNT = "fixture'account";
const SEARCH_FORMS = [
  'Ｃafé 東京タワー 한글 ＭＡＩＬ αΣ ΑΣΑ',
  'NOT OR NEAR a b c café CAFÉ',
  '서울 카페 東京 invoice',
  'synthetic archive notice',
];
const SEARCH_PHRASES = ['a "b"', 'OR', 'a*b', 'body:東京', '-café', '"', '', 'x\0OR y'];
const SEARCH_DOCS = ['a b', 'a bait b', 'a:b', 'body 東京', 'café OR', '東京タワー', '"a" "b"', 'x y'];

function ftsPhrasesNode(phrases, docs) {
  const { DatabaseSync } = require("node:sqlite");
  const raw = new DatabaseSync(":memory:");
  try {
    raw.exec("CREATE VIRTUAL TABLE docs USING fts5(body)");
    const insert = raw.prepare("INSERT INTO docs(body) VALUES (?)");
    for (const doc of docs) insert.run(doc);
    const match = raw.prepare("SELECT rowid FROM docs WHERE docs MATCH ? ORDER BY rowid");
    return phrases.map(text => {
      if (text.includes("\0")) return null;
      const phrase = '"' + text.replaceAll('"', '""') + '"';
      return { phrase, ids: match.all(phrase).map(row => row.rowid) };
    });
  } finally {
    raw.close();
  }
}

async function nodeWork(name, dir, mode) {
  const file = path.join(dir, name);
  if (name === "mbox-scan" || name === "mbox-archive") {
    const { entries } = require("../host/mail/mbox-reader");
    const handle = await fs.promises.open(path.join(dir, "mbox-scan"), "r");
    try {
      const rows = [];
      for await (const entry of entries(handle, 0, { variant: "mboxrd" })) {
        assert.ok(entry.raw && !entry.failure, "MBOX fixture did not parse");
        rows.push([entry.start, entry.end, digest(entry.raw)]);
      }
      return json(rows);
    } finally {
      await handle.close();
    }
  }
  if (name === "eml") {
    const { readEml } = require("../host/mail/eml-source");
    const { LIMITS } = require("../host/mail/mbox-reader");
    const { stamp } = require("../host/mail/mbox-import");
    const stat = fs.statSync(file);
    const result = await readEml({ source: file, size: stat.size, sourceStamp: stamp(stat) }, LIMITS, stamp, () => {});
    assert.ok(result.raw && !result.failure, "EML fixture did not parse");
    return json(digest(result.raw));
  }
  if (name === "sqlite-fts") {
    const { DatabaseSync } = require("node:sqlite");
    const db = new DatabaseSync(path.join(dir, "mail.sqlite"), { readOnly: true });
    try {
      const { sql, bindings } = JSON.parse(fs.readFileSync(file));
      return json(db.prepare(sql).all(...bindings).map(({ rowid }) => [rowid]));
    } finally {
      db.close();
    }
  }
  if (name === "sqlite-search") {
    const mailDb = require("../host/mail/db");
    const fixture = JSON.parse(fs.readFileSync(file, "utf8"));
    await mailDb.open(path.join(dir, "mail-search.sqlite"));
    try {
      const results = fixture.searches.map(options =>
        (options.timeline ? mailDb.timelineSearch(options) : mailDb.searchMessages(options)).map(row => row.id));
      const terms = fixture.terms.map(text => mailDb.inspectSearchTokens(text));
      const fts = ftsPhrasesNode(fixture.phrases, fixture.documents);
      const index = mailDb.inspectSearchTokens(fixture.index_sample).tokens.slice(0, 4000);
      return json({ results, terms, fts, index });
    } finally {
      await mailDb.close();
    }
  }
  if (name === "morrowj1-replay") {
    const { Persistence } = require("../host/mail/persistence");
    const store = new Persistence(path.join(dir, "replay-node", "journal.sqlite"), { startup: true });
    let database;
    try {
      database = await store.open();
      const rows = database.raw.prepare("SELECT id FROM fixture ORDER BY id").pluck().all();
      return json({ sequence: store.sequence, rows });
    } finally {
      database?.close();
      await store.close();
    }
  }
  if (name === "ipc") {
    const context = vm.createContext({ require: () => ({ contextBridge: { exposeInMainWorld() {} }, ipcRenderer: {} }) });
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/preload.js"), "utf8"), context, { timeout: 1000 });
    return json(vm.runInContext("({ invoke: Array.from(INVOKE), events: Array.from(EVENTS) })", context));
  }

  const bytes = fs.readFileSync(file);
  if (name === "mbox-frame") return Buffer.from("MFR1" + bytes.toString("latin1").replace(/(^|\n)(>*From )/g, "$1>$2"), "latin1");
  if (name === "mime") {
    const { decode } = require("../host/mail/mime-decoding");
    const { text, lossy, unsupported, uncertain } = decode(bytes, "windows-1252");
    assert.ok(!unsupported && !uncertain, "Unexpected MIME fallback");
    return Buffer.from(`MD1:${Number(lossy)}${text}`);
  }
  if (name === "mime-header") {
    const libmime = require("libmime");
    return Buffer.from(`MD1:0${libmime.decodeWords(bytes.toString("utf8"))}`);
  }
  if (name === "timeline") {
    const { splitText } = require("../host/timeline/extract");
    return json(JSON.parse(bytes).map(({ text, limit }) => splitText(text, limit)));
  }
  assert.equal(name, "zip-crc32");
  const { crc32 } = require("../host/mail/zip-bytes");
  const length = Number(mode);
  return Buffer.concat(Array.from({ length: bytes.length / length }, (_, index) =>
    u32(crc32(bytes.subarray(index * length, (index + 1) * length)))));
}

function build(crate, example) {
  const target = path.join(root, "rust", crate);
  run(crate + " build", "cargo", ["build", "--locked", "--release", "--manifest-path", path.join(target, "Cargo.toml"),
    "--target-dir", path.join(target, "target"), ...(example ? ["--example", example] : ["--bins"])]);
}

function sample(label, command, args, options) {
  const start = performance.now();
  const { stdout, stderr } = run(label, "/usr/bin/time", ["-lp", command, ...args], options);
  const elapsedMs = Math.round((performance.now() - start) * 10) / 10;
  const diagnostics = stderr.toString();
  const rssBytes = Number(diagnostics.match(/^\s*(\d+)\s+maximum resident set size$/m)?.[1]);
  assert.ok(rssBytes > 0, "Missing macOS RSS receipt");
  return { elapsedMs, rssBytes, stdout, diagnostics };
}

function desktop(dir, env) {
  const electronPath = require("electron");
  run("Electron SQLite ABI (run electron-builder install-app-deps if this fails)", electronPath,
    ["-e", 'new (require("better-sqlite3"))(":memory:").close()'], { env: { ...env, ELECTRON_RUN_AS_NODE: "1" } });
  const staged = path.join(dir, "native");
  for (const file of ["renderer", "rust/desktop-fixture", "rust/desktop-macos/src/preload.js"]) {
    const destination = path.join(staged, file);
    fs.mkdirSync(path.dirname(destination), { recursive: true });
    fs.cpSync(path.join(root, file), destination, { recursive: true });
  }
  const script = path.join(staged, "rust/desktop-fixture/smoke.js");
  const source = fs.readFileSync(script, "utf8");
  assert.ok(source.includes("rail.click();") && source.includes("assert(rows.map") &&
    source.includes('return "Saved theme applied'), "Native smoke markers changed");
  fs.writeFileSync(script, source.replace("rail.click();", "const templatesStarted = performance.now();\nrail.click();")
    .replace("assert(rows.map", "const templatesMs = performance.now() - templatesStarted;\nassert(rows.map")
    .replace('return "Saved theme applied', 'return `BENCH ${JSON.stringify({ didFinishEpochMs, templatesMs })}` + "; Saved theme applied')
    .replace(/^/, "const didFinishEpochMs = performance.timeOrigin + performance.now();\n"));
  const electron = run("Electron startup", process.execPath, ["scripts/check-electron-startup.cjs"], {
    env: { ...env, MORROW_BASELINE: "1" },
  }).stdout.toString().trim().split("\n").filter(line => line.startsWith("{")).map(line => JSON.parse(line));
  assert.deepEqual(electron.map(row => row.profile), ["fresh", "restart"]);
  const launchEpochMs = Date.now();
  const { elapsedMs, rssBytes, diagnostics, stdout } = sample("WKWebView smoke", binary("desktop-macos"), [staged, "--smoke"], { env });
  const metrics = JSON.parse(diagnostics.match(/^WKWebView BENCH (\{[^\n]+?\}); Saved theme applied/m)?.[1] || "null");
  assert.ok(metrics?.didFinishEpochMs > launchEpochMs && metrics.templatesMs > 0, "Missing native renderer timings");
  assert.match(stdout.toString(), /Rust Templates replies=4/);
  return { electron, native: { loadMs: Math.round(metrics.didFinishEpochMs - launchEpochMs),
    templatesMs: Math.round(metrics.templatesMs * 10) / 10, elapsedMs, rssBytes } };
}

async function seedMailSearchFixture(searchDbFile, count) {
  const Database = require("better-sqlite3");
  const mailDb = require("../host/mail/db");
  await mailDb.open(searchDbFile);
  const accountBoundary = count >= 10_000 ? Math.floor(count * 0.24) : Math.max(4, Math.floor(count * 0.6));
  try {
    for (const id of [SEARCH_ACCOUNT, "large", "small"]) {
      mailDb.insertAccount({ id, email: "owner@example.invalid", username: "fixture", profile: "custom",
        createdAt: 1, imapHost: "imap.invalid", imapPort: 993, imapTls: true,
        smtpHost: "smtp.invalid", smtpPort: 465, smtpTls: true });
      mailDb.replaceFolders(id, [{ path: "INBOX", name: "Inbox", wellKnown: "inbox" }, { path: "Archive", name: "Archive" }]);
    }
    await mailDb.checkpoint();
  } finally {
    await mailDb.close();
  }

  const subjectTokens = SEARCH_FORMS.map(form => mailDb.inspectSearchTokens("common " + form).tokens);
  const invoiceTokens = mailDb.inspectSearchTokens("common invoice").tokens;
  const senderTokensA = mailDb.inspectSearchTokens("common <sender@example.invalid>").tokens;
  const senderTokensB = mailDb.inspectSearchTokens("東京 sender").tokens;
  const bodyTokensA = mailDb.inspectSearchTokens("common 東京タワー café alpha").tokens;
  const bodyTokensB = mailDb.inspectSearchTokens("common rare 東京").tokens;

  const raw = new Database(searchDbFile);
  try {
    raw.pragma("journal_mode = OFF");
    raw.pragma("synchronous = OFF");
    raw.exec("BEGIN");
    const insertMessage = raw.prepare(`INSERT INTO messages (
      id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr,
      to_json, cc_json, bcc_json, date_iso, list_sort_ts, unread, starred, is_draft,
      has_attachments, text_body, attachments_json, body_complete, recipient_headers_json,
      draft_pending, from_display_name, from_address, date_source
    ) VALUES (?, ?, ?, ?, 1, ?, ?, '', ?, '["owner@example.invalid"]', '[]', '[]', ?, ?, 0, 0, 0, 0, ?, '[]', 1, '{}', 0, ?, 'sender@example.invalid', ?)`);
    const insertDoc = raw.prepare("INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?, ?, ?, ?)");
    const insertFts = raw.prepare("INSERT INTO message_fts (term, message_id, field) VALUES (?, ?, ?)");
    for (let index = 0; index < count; index++) {
      const id = `fixture-${index}`;
      const accountId = index < 2 ? "small" : index < accountBoundary ? SEARCH_ACCOUNT : "large";
      const folderPath = index % 3 ? "INBOX" : "Archive";
      const subject = index % 7 ? "common " + SEARCH_FORMS[index % 4] : "common invoice";
      const fromAddr = index % 11 ? "common <sender@example.invalid>" : "東京 sender";
      const fromDisplay = index % 13 ? "" : "Display sender";
      const textBody = index % 103 ? "common 東京タワー café alpha" : "common rare 東京";
      const dateIso = index % 5 ? "2026-07-01T00:00:00Z" : "2026-08-01T00:00:00Z";
      const dateSource = index % 17 ? "header" : "unknown";
      insertMessage.run(id, accountId, folderPath, index + 1, id, subject, fromAddr, dateIso, Math.floor(index / 4), textBody, fromDisplay, dateSource);
      insertDoc.run(id, subject, fromAddr, textBody);
      for (const term of index % 7 ? subjectTokens[index % 4] : invoiceTokens) insertFts.run(term, id, "subject");
      for (const term of index % 11 ? senderTokensA : senderTokensB) insertFts.run(term, id, "sender");
      for (const term of index % 103 ? bodyTokensA : bodyTokensB) insertFts.run(term, id, "body");
    }
    raw.exec("COMMIT");
    raw.pragma("journal_mode = DELETE");
  } finally {
    raw.close();
  }
}

async function seedMorrowJ1Fixture(dir, frames, rowsPerFrame) {
  const Database = require("better-sqlite3");
  const { Persistence } = require("../host/mail/persistence");
  const nodeDir = path.join(dir, "replay-node");
  const rustDir = path.join(dir, "replay-rust");
  fs.mkdirSync(nodeDir, { recursive: true });
  fs.mkdirSync(rustDir, { recursive: true });
  const nodeJournal = path.join(nodeDir, "journal.sqlite");
  const raw = new Database(nodeJournal);
  try {
    raw.exec("CREATE TABLE morrow_storage(id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);"
      + "INSERT INTO morrow_storage VALUES (1, 'bench-morrowj1', 0); CREATE TABLE fixture(id INTEGER PRIMARY KEY, subject TEXT)");
  } finally {
    raw.close();
  }
  const store = new Persistence(nodeJournal, { startup: true });
  let database;
  try {
    database = await store.open();
    database.close();
    database = null;
    const sql = "INSERT INTO fixture VALUES (?, ?)";
    for (let frame = 0; frame < frames; frame++) {
      const bindings = [];
      for (let row = 0; row < rowsPerFrame; row++) {
        const id = frame * rowsPerFrame + row + 1;
        bindings.push([id, id % 4 ? "Synthetic ordinary" : "Synthetic keyword 東京"]);
      }
      store.append([{ sql, bindings }]);
      store.committed();
    }
  } finally {
    database?.close();
    await store.close();
  }
  fs.copyFileSync(nodeJournal, path.join(rustDir, "journal.sqlite"));
  fs.copyFileSync(nodeJournal + ".journal", path.join(rustDir, "journal.sqlite.journal"));
  return {
    rustJournal: path.join(rustDir, "journal.sqlite"),
    journalBytes: fs.statSync(nodeJournal + ".journal").size,
  };
}

async function bench(mode) {
  assert.equal(`${process.platform}/${process.arch}`, "darwin/arm64", "Requires macOS arm64 for comparable RSS");
  const { DatabaseSync } = require("node:sqlite");
  const { dateBounds } = require("../host/mail/search-date-range");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-bench-"));
  const env = { PATH: process.env.PATH, TMPDIR: os.tmpdir(), HOME: dir, TZ: "UTC" };
  try {
    const scale = {
      smoke: {
        count: 10, zipCount: 2, zipSize: 4096, emlHeaders: 1, emlBodyLines: 1,
        frameReps: 10, mimeHeaderReps: 2, timelineRequests: 2,
        replayFrames: 2, replayBatch: 5, iterations: 1,
      },
      full: {
        count: 10_000, zipCount: 16, zipSize: 2 ** 20, emlHeaders: 5000, emlBodyLines: 1,
        frameReps: 100_000, mimeHeaderReps: 1000, timelineRequests: 128,
        replayFrames: 20, replayBatch: 500, iterations: 3,
      },
      "100k": {
        count: 100_000, zipCount: 96, zipSize: 2 ** 20, emlHeaders: 10_000, emlBodyLines: 95_000,
        frameReps: 500_000, mimeHeaderReps: 4000, timelineRequests: 128,
        replayFrames: 200, replayBatch: 500, iterations: 3,
      },
    }[mode];
    const { count, zipCount, zipSize } = scale;
    const message = "From: fixture@example.invalid\r\nSubject: Synthetic mail\r\n";
    const body = "\r\n>>From fixture\r\n";
    const emlBody = scale.emlBodyLines > 1
      ? "\r\n>>From fixture\r\n" + "Synthetic EML body line for 100k baseline.\r\n".repeat(scale.emlBodyLines)
      : body;
    const eml = Buffer.from(message + "X-Fixture: synthetic\r\n".repeat(scale.emlHeaders) + emlBody);
    const envelope = Buffer.from("From fixture Thu Jan  1 00:00:00 1970\r\n");
    const mbox = Buffer.concat(Array(count).fill(Buffer.concat([envelope, Buffer.from(message + body)])));
    const offsets = [];
    for (let index = mbox.indexOf(10); index !== -1; index = mbox.indexOf(10, index + 1)) offsets.push(index);
    const archive = json({ op: "entries", raw: Array.from(mbox), offsets, start: 0, variant: "mboxrd" });
    const frame = Buffer.from("From fixture\r\n>>From quoted\nSynthetic body\r\n".repeat(scale.frameReps));
    const mime = Buffer.alloc(mode === "smoke" ? 64 : 256 * 1024, 0xe9);
    const mimeHeader = Buffer.from("Subject: " + Array.from({ length: scale.mimeHeaderReps },
      () => "=?UTF-8?B?5ZCI5oiQ5Y2X6YCZ?= =?UTF-8?Q?caf=C3=A9?=").join(" "));
    const zip = Buffer.alloc(zipCount * zipSize, 0x5a);
    const timeline = json(Array.from({ length: scale.timelineRequests }, () =>
      ({ op: "split", text: "字 🌱 synthetic \\ \"\n".repeat(mode === "smoke" ? 4 : 512), limit: 512 })));
    const fts = json({ sql: "SELECT rowid FROM fixture WHERE fixture MATCH ? ORDER BY rowid LIMIT ?", bindings: ["keyword", 512] });
    const dbFile = path.join(dir, "mail.sqlite");
    const db = new DatabaseSync(dbFile);
    try {
      db.exec("CREATE VIRTUAL TABLE fixture USING fts5(subject, tokenize='unicode61'); BEGIN");
      const insert = db.prepare("INSERT INTO fixture VALUES (?)");
      for (let index = 0; index < count; index++) insert.run(index % 4 ? "Synthetic ordinary" : "Synthetic keyword 東京");
      db.exec("COMMIT");
    } finally {
      db.close();
    }
    const searchDbFile = path.join(dir, "mail-search.sqlite");
    await seedMailSearchFixture(searchDbFile, count);
    const { rustJournal, journalBytes } = await seedMorrowJ1Fixture(dir, scale.replayFrames, scale.replayBatch);

    const searchCases = [
      { query: '東京* "Café"' },
      { query: "한글" },
      { query: "common", accountId: SEARCH_ACCOUNT, dateFrom: "2026-07-01", dateThrough: "2026-07-31", limit: 100 },
      { query: "common rare", accountId: "large", folderId: "INBOX", limit: 40 },
      { query: "common", sortBy: "invalid", sortDirection: "asc", timeline: true },
      ...["date", "subject", "sender", "recipient"].map(sortBy => ({ query: "cafe", sortBy, sortDirection: "asc", limit: 25 })),
    ];
    const indexSample = Array.from({ length: mode === "smoke" ? 16 : 4001 }, (_, i) => `郵件${i}`).join(" ");
    const searchNodePayload = json({
      searches: searchCases, terms: SEARCH_FORMS, phrases: SEARCH_PHRASES, documents: SEARCH_DOCS, index_sample: indexSample,
    });
    const searchRustPayload = json({
      searches: searchCases.map(caseOptions => {
        const { from, before } = dateBounds(caseOptions);
        return { ...caseOptions, dateFrom: from, dateBefore: before };
      }),
      terms: SEARCH_FORMS, phrases: SEARCH_PHRASES, documents: SEARCH_DOCS, index_sample: indexSample,
    });

    const source = {
      "mbox-scan": mbox, "mbox-frame": frame, eml, mime, "mime-header": mimeHeader,
      "zip-crc32": zip, timeline, "sqlite-fts": fts, "sqlite-search": searchNodePayload,
    };
    for (const [name, bytes] of Object.entries(source)) fs.writeFileSync(path.join(dir, name), bytes);

    for (const crate of ["mbox-scan", "mboxrd-frame", "eml-header", "mime-decode", "zip-crc32", "cached-mail-page"]) build(crate);
    build("mbox-archive", "parity");
    build("sqlite-fts", "parity");
    build("timeline-ai-core", "parity");
    build("ipc-bridge", "inventory");
    if (mode === "full") build("desktop-macos");
    const asNode = (name, arg = "") => [process.execPath, [__filename, "--worker", name, dir, arg]];
    const cases = [
      ["mbox-scan", asNode("mbox-scan"), { MORROW_MBOX_SCAN: binary("mbox-scan") }],
      ["mbox-archive", [binary("mbox-archive", "examples/parity"), [binary("mboxrd-frame"), binary("eml-header")], archive]],
      ["mbox-frame", [binary("mboxrd-frame"), [], frame]],
      ["eml", asNode("eml"), { MORROW_RUST_EML_HEADER: binary("eml-header") }],
      ["mime", [binary("mime-decode"), ["body", "windows-1252"], mime]],
      ["mime-header", [binary("mime-decode"), ["header"], mimeHeader]],
      ["zip-crc32", [binary("zip-crc32"), [], Buffer.concat([u32(zipCount),
        ...Array.from({ length: zipCount }, (_, i) => Buffer.concat([u32(zipSize), zip.subarray(i * zipSize, (i + 1) * zipSize)]))])]],
      ["sqlite-fts", [binary("cached-mail-page"), [dbFile], fts]],
      ["sqlite-search", [binary("sqlite-fts", "examples/parity"), ["search", searchDbFile], searchRustPayload]],
      ["morrowj1-replay", [binary("sqlite-fts", "examples/parity"), ["replay", rustJournal]]],
      ["timeline", [binary("timeline-ai-core", "examples/parity"), [], timeline]],
      ["ipc", [binary("ipc-bridge", "examples/inventory"), []]],
    ];
    const [[rustSqlite]] = JSON.parse(run("Rust SQLite version", binary("cached-mail-page"), [dbFile],
      { input: json({ sql: "SELECT sqlite_version()", bindings: [] }), env }).stdout);
    console.log(JSON.stringify({ mode, revision: run("Git revision", "git", ["rev-parse", "HEAD"]).stdout.toString().trim(),
      host: { os: run("macOS version", "/usr/bin/sw_vers", ["-productVersion"]).stdout.toString().trim(),
        osBuild: run("macOS build", "/usr/bin/sw_vers", ["-buildVersion"]).stdout.toString().trim(), cpu: os.cpus()[0].model, arch: process.arch, node: process.version, nodeSqlite: process.versions.sqlite, rustSqlite,
        rustc: run("Rust version", "rustc", ["--version"]).stdout.toString().trim() },
      fixture: { mboxMessages: count, sqliteRows: count, sqliteBytes: fs.statSync(dbFile).size,
        searchRows: count, searchBytes: fs.statSync(searchDbFile).size, searchQueries: searchCases.length,
        morrowJ1Frames: scale.replayFrames, morrowJ1Rows: scale.replayFrames * scale.replayBatch, morrowJ1Bytes: journalBytes,
        zipEntries: zipCount, zipEntryBytes: zipSize, timelineRequests: scale.timelineRequests,
        archiveRequestBytes: archive.length, bytes: Object.fromEntries(Object.entries(source).map(([name, bytes]) => [name, bytes.length])) } }));
    for (const [name, [exe, args, input], extraEnv] of cases) {
      const node = [], rust = [];
      let hash;
      for (let index = 0; index < scale.iterations; index++) {
        const [nodeExe, nodeArgs] = asNode(name, zipSize);
        const left = sample(name + " Node", nodeExe, nodeArgs, { env });
        const right = sample(name + " Rust", exe, args, { input, env: { ...env, ...extraEnv } });
        let comparable = right.stdout;
        if (name === "ipc") {
          const { invoke, events } = JSON.parse(right.stdout);
          comparable = json({ invoke, events });
        }
        if (name === "mbox-archive") {
          const result = JSON.parse(right.stdout);
          assert.equal(result.error, null, "Rust archive fixture did not parse");
          comparable = json(result.entries.map(entry => {
            assert.ok(entry.raw && !entry.failure, "Rust archive entry did not parse");
            return [entry.start, entry.end, digest(Buffer.from(entry.raw))];
          }));
        }
        if (name === "sqlite-search") {
          const { results, terms, fts: phraseResults, index: indexed } = JSON.parse(right.stdout);
          comparable = json({
            results,
            terms: terms.map(({ tokens, overlong }) => ({ tokens, overlong })),
            fts: phraseResults.map(entry => (entry ? { phrase: entry.phrase, ids: entry.ids } : null)),
            index: indexed,
          });
        }
        if (name === "morrowj1-replay") {
          const { sequence, rows } = JSON.parse(right.stdout);
          comparable = json({ sequence, rows });
        }
        hash ??= digest(left.stdout);
        assert.equal(digest(left.stdout), hash, `${name} Node output drift`);
        assert.equal(digest(comparable), hash, `${name} Rust output differs`);
        node.push([left.elapsedMs, left.rssBytes]);
        rust.push([right.elapsedMs, right.rssBytes]);
      }
      console.log(JSON.stringify({ name, sha256: hash, node, rust }));
    }
    if (mode === "full") console.log(JSON.stringify({ desktop: desktop(dir, env) }));
  } finally {
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 3 });
  }
}

function parseMode(argv) {
  if (!argv.length) return "full";
  if (argv.length === 1 && argv[0] === "--smoke") return "smoke";
  if (argv.length === 1 && argv[0] === "--scale=100k") return "100k";
  if (argv.length === 2 && argv[0] === "--scale" && argv[1] === "100k") return "100k";
  throw new Error("Usage: node scripts/bench-rust-baseline.cjs [--smoke | --scale 100k]");
}

async function main() {
  const [option, ...args] = process.argv.slice(2);
  if (option === "--worker") {
    process.stdout.write(await nodeWork(...args));
  } else {
    await bench(parseMode(process.argv.slice(2)));
  }
}

main().catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});

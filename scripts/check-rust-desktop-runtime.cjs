"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const Database = require("./fixtures/rust-parity/sqlite-db");
const { requests, expected } = loadParityFixture("desktop-runtime.json.gz");

const root = path.join(__dirname, "..");
const crate = path.join(root, "rust", "desktop-runtime");

function sha256File(filePath) {
  return createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function buildParityBinary() {
  const build = spawnCargo([
    "build", "--locked", "--manifest-path", path.join(crate, "Cargo.toml"),
    "--example", "parity", "--message-format=json",
  ], { encoding: "utf8", maxBuffer: 16 * 1024 * 1024, timeout: 180_000 });
  if (build.error) throw build.error;
  assert.equal(build.status, 0, build.stderr);
  const artifact = build.stdout
    .trim()
    .split("\n")
    .filter(Boolean)
    .map(line => JSON.parse(line))
    .find(event => event.reason === "compiler-artifact" && event.target?.name === "parity" && event.executable);
  assert.ok(artifact, "Cargo did not report desktop-runtime parity executable");
  return artifact.executable;
}

function seedReadOnlySmokeDb(profileDir) {
  fs.mkdirSync(profileDir, { recursive: true, mode: 0o700 });
  const dbPath = path.join(profileDir, "mail.sqlite");
  const db = new Database(dbPath);
  try {
    db.exec(`
      CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
      INSERT INTO morrow_storage VALUES (1, 'smoke-readonly-check', 1);
      CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
      INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom', 'Owner');
      CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
      INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
      CREATE TABLE messages (
        id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
        subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
        from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
        date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
        list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
        starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
        has_attachments INTEGER NOT NULL DEFAULT 0,
        text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
        body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
        to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
        bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]',
        rfc_message_id TEXT, in_reply_to TEXT, has_body INTEGER DEFAULT 1
      );
      CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
      CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
      INSERT INTO messages (
        id, account_id, folder_path, subject, snippet, from_addr, from_address,
        from_display_name, date_iso, list_sort_ts, text_body, html_body
      ) VALUES
        ('m-indexed', 'syn-1', 'INBOX', 'Indexed Subject', 'Snip',
         'idx@example.invalid', 'idx@example.invalid', 'Idx',
         '2026-07-10T10:00:00Z', 1780000000100, 'Body indexedkw token', '<p>Indexed</p>'),
        ('m-unindexed-subj', 'syn-1', 'INBOX', 'LegacyQuarterly Report', 'Snip',
         'old@example.invalid', 'old@example.invalid', 'Legacy Sender',
         '2026-07-10T10:01:00Z', 1780000000200, 'Plain body', '<p>Plain</p>'),
        ('m-unindexed-body', 'syn-1', 'INBOX', 'Old Mail', 'Snip',
         'old2@example.invalid', 'old2@example.invalid', 'Old2',
         '2026-07-10T10:02:00Z', 1780000000300, 'Context before unindexedneedle token here', '<p>Body</p>'),
        ('m-unindexed-html', 'syn-1', 'INBOX', 'HTML Legacy', 'Snip',
         'old3@example.invalid', 'old3@example.invalid', 'Old3',
         '2026-07-10T10:03:00Z', 1780000000400, NULL, '<p>Pure HtmlFallbackNeedle text</p>'),
        ('m-unindexed-cjk', 'syn-1', 'INBOX', '東京レガシー 請求書', 'Snip',
         'old4@example.invalid', 'old4@example.invalid', 'Old4',
         '2026-07-10T10:04:00Z', 1780000000500, 'Body', '<p>Body</p>');
      INSERT INTO message_fts_doc (message_id, subject, sender, body)
        VALUES ('m-indexed', 'Indexed Subject', 'Idx <idx@example.invalid>', 'Body indexedkw token');
      INSERT INTO message_fts (term, message_id, field) VALUES
        ('indexed', 'm-indexed', 'subject'),
        ('indexedkw', 'm-indexed', 'body');
    `);
    db.pragma("journal_mode = DELETE");
  } finally {
    db.close();
  }
  return dbPath;
}

function verifySmokeReadOnlySearch(parityExe, workDir) {
  const smokeDir = path.join(workDir, "smoke-readonly-profile");
  const dbPath = seedReadOnlySmokeDb(smokeDir);
  const aiJsonPath = path.join(smokeDir, "ai.json");
  fs.writeFileSync(
    aiJsonPath,
    JSON.stringify({
      baseUrl: "https://api.example.invalid/v1",
      model: "legacy-model",
      apiKey: "sk-smoke-readonly-preserve-9999",
    }),
    { mode: 0o600 },
  );
  const sidecars = ["mail.sqlite-wal", "mail.sqlite-shm", "mail.sqlite-journal", "mail.sqlite.journal"];
  for (const name of sidecars) {
    assert.equal(fs.existsSync(path.join(smokeDir, name)), false, `Unexpected pre-existing sidecar ${name}`);
  }
  const beforeSha = sha256File(dbPath);
  const beforeAiSha = sha256File(aiJsonPath);
  const blockedExportPath = path.join(workDir, "smoke-readonly-export.txt");

  const searchSpecs = [
    { channel: "mail:searchLocal", query: "unindexedneedle", expectedId: "m-unindexed-body", preview: true },
    { channel: "mail:search", query: "legacyquarterly", expectedId: "m-unindexed-subj", preview: false },
    { channel: "mail:searchLocal", query: "htmlfallbackneedle", expectedId: "m-unindexed-html", preview: true },
    { channel: "mail:search", query: "東京レガシー", expectedId: "m-unindexed-cjk", preview: false },
    { channel: "mail:searchLocal", query: "indexedkw", expectedId: "m-indexed", preview: true },
  ];
  const ipcRequests = [
    ...searchSpecs.map(spec => ({
      channel: spec.channel,
      payload: { query: spec.query, accountId: "syn-1", includeSearchPreview: spec.preview },
    })),
    { channel: "mail:listFromCache", payload: { accountId: "syn-1", folderId: "INBOX", limit: 20, offset: 0 } },
    { channel: "mail:searchSender", payload: { address: "idx@example.invalid", limit: 20 } },
    { channel: "mail:suggestRecipients", payload: { query: "idx", limit: 8 } },
    { channel: "mail:listScheduled", payload: { summary: true } },
    { channel: "host:aiGetConfig" },
    { channel: "host:getDebugLog", payload: { action: "export", targetPath: blockedExportPath, content: "blocked" } },
    { channel: "host:updateManual" },
  ];

  const res = spawnSync(parityExe, ["--smoke-readonly", smokeDir], {
    input: JSON.stringify(ipcRequests),
    encoding: "utf8",
    maxBuffer: 8 * 1024 * 1024,
    timeout: 60_000,
  });
  if (res.error) throw res.error;
  assert.equal(res.status, 0, res.stderr);

  const replies = JSON.parse(res.stdout);
  assert.equal(replies.length, ipcRequests.length);
  for (let i = 0; i < searchSpecs.length; i++) {
    const spec = searchSpecs[i];
    const reply = replies[i];
    assert.equal(reply?.value?.success, true, `${spec.channel}(${spec.query}) failed: ${JSON.stringify(reply)}`);
    const rows = reply.value.data;
    assert.equal(rows.length, 1, `${spec.channel}(${spec.query}) expected 1 row, got ${rows.length}`);
    assert.equal(rows[0].id, spec.expectedId, `${spec.channel}(${spec.query}) returned wrong id`);
    if (spec.preview) {
      assert.ok(typeof rows[0]?.searchPreview?.text === "string" && rows[0].searchPreview.text.length > 0,
        `${spec.channel}(${spec.query}) missing searchPreview`);
    }
  }

  const listReply = replies[searchSpecs.length];
  assert.equal(listReply?.value?.success, true);
  assert.equal(listReply?.value?.data?.total, 5);
  const senderReply = replies[searchSpecs.length + 1];
  assert.equal(senderReply?.value?.success, true);
  assert.equal(senderReply?.value?.data?.rows?.length, 1);
  const suggestReply = replies[searchSpecs.length + 2];
  assert.equal(suggestReply?.value?.success, true);
  const scheduledReply = replies[searchSpecs.length + 3];
  assert.equal(scheduledReply?.value?.success, true);
  assert.equal(scheduledReply?.value?.data?.outboxTotal, 0);
  const aiReply = replies[searchSpecs.length + 4];
  assert.equal(aiReply?.value?.hasKey, true);
  const exportReply = replies[searchSpecs.length + 5];
  assert.equal(exportReply?.value?.success, false);
  assert.equal(fs.existsSync(blockedExportPath), false, "--smoke-readonly must refuse debug log export");
  const manualReply = replies[searchSpecs.length + 6];
  assert.equal(manualReply?.value?.manualRequired, true);
  assert.equal(manualReply?.value?.error, "Manual update in parity fixture.");

  assert.equal(sha256File(dbPath), beforeSha, "--smoke read paths mutated mail.sqlite SHA-256");
  assert.equal(sha256File(aiJsonPath), beforeAiSha, "--smoke-readonly mutated ai.json SHA-256");
  for (const name of sidecars) {
    assert.equal(fs.existsSync(path.join(smokeDir, name)), false, `--smoke read paths created sidecar ${name}`);
  }
  const verifyDb = new Database(dbPath, { readonly: true });
  try {
    assert.equal(verifyDb.pragma("integrity_check", { simple: true }), "ok");
    const docCount = verifyDb.prepare("SELECT COUNT(*) FROM message_fts_doc").pluck().get();
    assert.equal(docCount, 1, "--smoke read paths wrote message_fts_doc");
    const indexCount = verifyDb
      .prepare("SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name LIKE 'idx_messages_%'")
      .pluck()
      .get();
    assert.equal(indexCount, 0, "--smoke-readonly must not create live indexes in StrictSynthetic DB");
  } finally {
    verifyDb.close();
  }
  console.log("desktop-runtime --smoke SQLite read-only invariant passed (5 search/read paths, SHA-256 unchanged).");

  const emptySmokeDir = path.join(workDir, "smoke-readonly-empty");
  fs.mkdirSync(emptySmokeDir, { recursive: true, mode: 0o700 });
  const emptyRequests = [
    { channel: "mail:listAccounts" },
    { channel: "mail:listScheduled", payload: { summary: true } },
    { channel: "mail:connectImapSmtp", payload: {} },
  ];
  const emptyRes = spawnSync(parityExe, ["--smoke-readonly", emptySmokeDir], {
    input: JSON.stringify(emptyRequests),
    encoding: "utf8",
    maxBuffer: 8 * 1024 * 1024,
    timeout: 60_000,
  });
  if (emptyRes.error) throw emptyRes.error;
  assert.equal(emptyRes.status, 0, emptyRes.stderr);
  const emptyReplies = JSON.parse(emptyRes.stdout);
  assert.equal(emptyReplies.length, emptyRequests.length);
  assert.equal(
    fs.existsSync(path.join(emptySmokeDir, "mail.sqlite")),
    false,
    "--smoke-readonly on empty profile must not create mail.sqlite",
  );
  assert.deepEqual(
    fs.readdirSync(emptySmokeDir),
    [],
    "--smoke-readonly on empty profile must create zero files",
  );
  console.log("desktop-runtime --smoke-readonly empty profile zero-file invariant passed.");
}

async function main() {
  const smokeReadOnlyOnly = process.argv.includes("--smoke-readonly-only");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-desktop-parity-"));
  process.env.MORROW_USER_DATA = dir;
  try {
    const parityExe = buildParityBinary();
    if (!smokeReadOnlyOnly) {
      const result = spawnSync(parityExe, [], {
        input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 8 * 1024 * 1024, timeout: 180_000,
      });
      if (result.error) throw result.error;
      assert.equal(result.status, 0, result.stderr);
      const actual = JSON.parse(result.stdout);
      assert.equal(actual.length, expected.length);
      for (let i = 0; i < expected.length; i++) {
        assert.deepEqual(actual[i], expected[i], `desktop-runtime fixture ${i + 1}: ${requests[i].op}`);
      }
      console.log(`desktop-runtime parity passed (${actual.length} fixtures).`);
    }

    verifySmokeReadOnlySearch(parityExe, dir);

    if (!smokeReadOnlyOnly) {
      const listed = spawnCargo([
        "test", "--locked", "--manifest-path", path.join(crate, "Cargo.toml"),
        "--", "live_core::ai_", "--list",
      ], { encoding: "utf8", timeout: 120_000 });
      if (listed.error) throw listed.error;
      assert.equal(listed.status, 0, listed.stderr);
      const testLines = listed.stdout.split(/\r?\n/).map(line => line.trim());
      const draftTests = testLines
        .filter(line => /^live_core::ai_draft_write::tests::.*: test$/.test(line));
      assert.ok(draftTests.length >= 4, `Expected >=4 ai_draft_write unit tests, found ${draftTests.length}`);
      const summaryTranslateTests = testLines
        .filter(line => /^live_core::ai_summary_translate::tests::.*: test$/.test(line));
      assert.ok(
        summaryTranslateTests.length >= 4,
        `Expected >=4 ai_summary_translate unit tests, found ${summaryTranslateTests.length}`,
      );

      const listedW1a = spawnCargo([
        "test", "--locked", "--manifest-path", path.join(crate, "Cargo.toml"),
        "--", "live_core::tests::w1_a_", "--list",
      ], { encoding: "utf8", timeout: 120_000 });
      if (listedW1a.error) throw listedW1a.error;
      assert.equal(listedW1a.status, 0, listedW1a.stderr);
      const w1aTests = listedW1a.stdout
        .split(/\r?\n/)
        .map(line => line.trim())
        .filter(line => /^live_core::tests::w1_a_.*: test$/.test(line));
      assert.ok(w1aTests.length >= 4, `Expected >=4 w1_a_ unit tests, found ${w1aTests.length}`);

      const listedBu4 = spawnCargo([
        "test", "--locked", "--manifest-path", path.join(crate, "Cargo.toml"),
        "--", "live_core::tests::bu4_", "--list",
      ], { encoding: "utf8", timeout: 120_000 });
      if (listedBu4.error) throw listedBu4.error;
      assert.equal(listedBu4.status, 0, listedBu4.stderr);
      const bu4Tests = listedBu4.stdout
        .split(/\r?\n/)
        .map(line => line.trim())
        .filter(line => /^live_core::tests::bu4_.*: test$/.test(line));
      assert.ok(bu4Tests.length >= 5, `Expected >=5 bu4_ wiring tests, found ${bu4Tests.length}`);

      const unit = spawnCargo([
        "test", "--locked", "--manifest-path", path.join(crate, "Cargo.toml"),
      ], { stdio: "inherit", timeout: 180_000 });
      if (unit.error) throw unit.error;
      assert.equal(unit.status, 0, "desktop-runtime unit tests failed");
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});

"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { EventEmitter } = require("node:events");
const fs = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const { createAttachmentCache, LIMITS } = require("../host/mail/attachment-cache");
const { createAttachmentRequests } = require("../host/mail/attachment-requests");
const { createAttachmentSaveList } = require("../host/mail/attachment-save-list");
const { createBodyProgress } = require("../host/mail/body-progress");
const { createSavedAttachmentLocations } = require("../host/mail/saved-attachment-location");
const preview = require("../host/mail/attachment-data-preview");
const filename = require("../shared/attachment-filename");
const { zipFiles } = require("../host/mail/zip-bytes");

const root = path.resolve(__dirname, "..");
const MiB = 1024 * 1024;
const cases = [];
const compare = (label, request, expected) => cases.push({ label, request, expected });

function run(command, args, input) {
  const result = spawnSync(command, args, { encoding: "utf8", input, timeout: 90_000, maxBuffer: 16 * MiB });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr || result.stdout);
  return result.stdout;
}

async function observed(action) {
  try { return await action(); }
  catch (error) { return { error: { code: error.code || "attachment", message: error.message } }; }
}

async function keysAndRequests() {
  const source = await fs.readFile(path.join(root, "host/mail/engine.js"), "utf8");
  const names = ["attachmentConnection", "attachmentSnapshotKey", "attachmentPartKey", "attachmentSelection", "selectableAttachments"];
  const definitions = names.map(name => {
    const start = source.indexOf(`\nfunction ${name}(`);
    const end = source.indexOf("\n}", start);
    assert.ok(start >= 0 && end > start, `Cannot find production ${name}`);
    return source.slice(start, end + 2);
  });
  const boundedKey = source.match(/remoteItems\.push\(\{ key: ([^\n]+), item, index \}\);/);
  assert.ok(boundedKey, "Cannot find the engine's bounded transfer key");
  const epochKey = Symbol("account epoch");
  let messageId, files;
  const mailbox = "mailbox", rowId = "message";
  const engine = new Function("db", "localFolders", "ACCOUNT_EPOCH", "attachmentTransfers", `
    ${definitions.join("\n")}
    function transferKey(partKey, fileLimit) { return ${boundedKey[1]}; }
    return { ${names.join(", ")}, transferKey };
  `)({
    messageById(id) {
      messageId = id ?? null;
      return id === rowId ? { account_id: mailbox, attachments_json: JSON.stringify(files) } : null;
    },
    jsonList: JSON.parse,
  }, { isMessage: () => false }, epochKey, { LIMITS });

  const account = { id: mailbox, created_at: "36\"\\\n", username: "測試😀", imap_host: "fixture.invalid", imap_port: 993, imap_tls: 1 };
  const row = { id: rowId, folder_path: "Inbox\u2028", uid: 17, uid_validity: 4, gmail_id: null,
    rfc_message_id: "<fixture@example.invalid>", attachments_json: '[{"id":"2.1"}]' };
  for (const [i, key] of [
    { account, row, epoch: 2, id: "2.1", limit: LIMITS.fileBytes },
    { account: { ...account, mail_transport: "gmail_api", gmail_generation: 3 }, row, epoch: 3, id: 21, limit: MiB },
    { account, row: { ...row, uid: 18, attachments_json: "[]" }, epoch: 2, id: null, limit: 0 },
    { account, row: {}, limit: LIMITS.fileBytes },
    ...[1e-6, 1e-7, 1e20, 1e21, 1000000000000000100, -0, [null, 21], { local: true }].map(id =>
      ({ account, row, epoch: 2, id, limit: MiB })),
  ].entries()) {
    const connection = engine.attachmentConnection(key.account);
    const snapshot = engine.attachmentSnapshotKey({ ...key.account, [epochKey]: key.epoch }, key.row, connection);
    const part = engine.attachmentPartKey(snapshot, key.id);
    compare(`cache key ${i}`, { op: "keys", ...key }, { connection, snapshot, part, transfer: engine.transferKey(part, key.limit) });
  }

  const requests = createAttachmentRequests();
  for (const [i, id] of [undefined, null, "A_7-a", "a".repeat(100), "a".repeat(101), "", "a\n", "a/b", "é", 5, false, []].entries()) {
    const expected = await observed(() => {
      const job = requests.begin({ requestId: id });
      job.finish();
      if (id != null) return job.id;
      assert.match(job.id, /^[0-9a-f-]{36}$/);
      return null; // UUID generation belongs to the adapter.
    });
    compare(`request ID ${i}`, { op: "requestId", id }, expected);
  }

  const available = [{ id: 0, filename: "first" }, { id: 42 }, { id: "2.1" }, { id: false }, { id: "" }];
  for (const [i, [params, all, input = available]] of [
    [{ messageId: rowId, emailId: "other" }, false],
    [{ messageId: "", emailId: rowId, attachmentId: "42", accountId: mailbox }, false],
    [{ emailId: rowId, attachmentId: false }, false],
    [{ emailId: rowId, attachmentId: "absent" }, false],
    [{ emailId: rowId, attachmentId: 42 }, false, [...available, { id: "42" }]],
    [{ emailId: rowId, attachmentId: 42 }, false, [...available, null]],
    [{ emailId: rowId, attachmentId: 42, accountId: "other" }, false],
    [{ messageId: "other", emailId: rowId }, false],
    [{ emailId: rowId }, true],
    [{ emailId: rowId, attachmentIds: ["2.1", 42, "42", "2.1"] }, true],
    [{ emailId: rowId, attachmentIds: [] }, true],
    [{ emailId: rowId, attachmentIds: "2.1" }, true],
    [{ emailId: rowId, attachmentIds: [42, 0] }, true],
    [{ emailId: rowId, attachmentIds: [42] }, true, [...available, { id: "42" }]],
  ].entries()) {
    files = input;
    const expected = await observed(() => {
      const picked = engine.attachmentSelection(params, all);
      return { messageId, files: picked?.files ?? null };
    });
    compare(`selection ${i}`, { op: "selection", params, all, rowId, mailbox, files }, expected);
  }
}

async function completedCache() {
  const limits = { bytes: 9, entryBytes: 5, entries: 3, ttlMs: 60_000 };
  const get = (key, size, generation, extra = {}) => ({ action: "get", key, size, generation, ...extra });
  const describe = (key, extra = {}) => ({ action: "describe", key, ...extra });
  const read = (key, generation, maxBytes) => ({ action: "read", key, generation, maxBytes });
  const steps = [
    get("a", 3, "a1"), get("b", 3, "b1", { fill: 17 }), get("c", 2, "c1"),
    describe("a"), read("a", "a1", 3), read("a", "a1", 2), read("a", "a1", 3.5), read("a", "a1", 0),
    get("d", 1, "d1", { account: "second" }), describe("a"), describe("d"),
    get("b", 99, "unused"), get("e", 5, "e1"), describe("c"), describe("b"),
    get("large", 6, "unused"), describe("large"), { action: "invalidate", account: "second" }, describe("e"),
    describe("b", { at: 60_010 }), describe("b", { at: 60_011 }), get("b", 2, "b2", { at: 60_011 }),
    { ...read("b", "b1", 2), at: 60_011 }, { ...read("b", "b2", 2), at: 60_011 },
    get("empty", 0, "empty1", { at: 60_012 }), { ...read("empty", "empty1", 1), at: 60_012 },
  ].map((step, i) => ({ at: i + 10, ...step }));
  const cache = createAttachmentCache(limits), generations = new Map(), results = [];
  const wallTime = Date.now;
  try {
    for (const { action, key, size, fill = 0, at, account = "mailbox", generation, maxBytes } of steps) {
      Date.now = () => at;
      let result = null;
      if (action === "get") {
        let cached = false;
        const [data] = await cache.getMany([{ key }], { accountId: account,
          onProgress: progress => { if (progress.cached) cached = true; },
          load: ([entry]) => entry.complete(Buffer.alloc(size, fill)),
        });
        if (!cached) generations.set(generation, cache.describeCompleted(account, key)?.generation);
        result = { size: data.length, first: data[0] ?? null, cached };
      } else if (action === "describe") result = cache.describeCompleted(account, key)?.size ?? null;
      else if (action === "read") result = cache.readCompleted(account, key, generations.get(generation), maxBytes)?.length ?? null;
      else cache.invalidateAccount(account);
      const { bytes, entries } = cache.stats();
      results.push({ result, bytes, entries });
    }
  } finally {
    Date.now = wallTime;
    cache.clear();
  }
  assert.equal(results[9].result, null, "describe/read leave the oldest entry in place");
  assert.deepEqual(results[11].result, { size: 3, first: 17, cached: true });
  assert.equal(results[13].result, null, "a hit protects the entry from the next byte-budget eviction");
  assert.deepEqual(results.slice(19, 21).map(row => row.result), [3, null]);
  compare("completed cache eviction and expiry", { op: "cache", limits, steps }, results);
}

async function previews() {
  for (const file of [null, { filename: "Raw.CSV" }, { name: "a.TSV", contentType: " TEXT/PLAIN " },
    { filename: "a.zip", mimeType: "text/plain" }, { filename: "a.csv", mimeType: "image/png" },
    { filename: "a.txt", mimeType: "\uFEFFAPPLICATION/CSV ; charset=utf-8" },
    { filename: "a.zip", mimeType: "application/octet-stream" }, { mimeType: ["APPLICATION/ZIP"] },
    { filename: "a.csv", mimeType: [], contentType: "image/png" }, { contentType: "text/tab-separated-values" }]) {
    const kind = preview.kind(file);
    compare(`preview classification ${JSON.stringify(file)}`, { op: "kind", file }, { kind, maxBytes: preview.maxBytes(kind) });
  }
  const archive = zipFiles([{ name: "報表.csv", data: Buffer.from("1,2") }, { name: "empty.txt", data: Buffer.alloc(0) }]);
  const legacy = zipFiles([{ name: "e.txt", data: Buffer.from("legacy filename") }]);
  const central = legacy.readUInt32LE(legacy.length - 6);
  legacy.writeUInt16LE(0, 6);
  legacy.writeUInt16LE(0, central + 8);
  legacy[30] = legacy[central + 46] = 0x82; // CP437 é in the local and central name.
  const split = Buffer.from(archive);
  split.writeUInt16LE(1, split.length - 18);
  const many = zipFiles(Array.from({ length: 251 }, (_, i) => ({ name: `${i}.txt`, data: Buffer.alloc(0) })));
  const clippedPrefix = "\\\t" + "a".repeat(4093);
  const clippedText = clippedPrefix + "🦀";
  const data = [
    { kind: "csv", text: "AB" },
    { kind: "csv", text: clippedText },
    { kind: "csv", text: "" }, { kind: "csv", text: "\uFEFF" }, { kind: "tsv", text: "\r\n\t\r" },
    { kind: "csv", text: '\uFEFFa,b\r\n"quoted, value","escaped ""quote"""\r\n"two\nlines",\r' },
    { kind: "tsv", text: 'Name\t"a\tb"\n🦀\tsecond\t' },
    { kind: "csv", text: "a".repeat(4095) + "🦀," + "x,".repeat(34) + "\n" + "ok\n".repeat(101) },
    { kind: "csv", text: 'ok\n'.repeat(100) + '"unterminated' }, { kind: "csv", text: '"quoted" extra' },
    { kind: "csv", text: 'bare"quote' }, { kind: "tsv", text: "value\0" }, { kind: "csv", hex: "ff" },
    { kind: "csv", length: MiB }, { kind: "tsv", length: MiB + 1 },
    { kind: "zip", hex: archive.toString("hex") }, { kind: "zip", hex: legacy.toString("hex") },
    { kind: "zip", hex: zipFiles([]).toString("hex") },
    { kind: "zip", hex: "" }, { kind: "zip", hex: split.toString("hex") },
    { kind: "zip", hex: many.toString("hex") }, { kind: "zip", length: 16 * MiB }, { kind: "zip", length: 16 * MiB + 1 },
  ];
  const helperKeys = ["MORROW_RUST_ZIP_DIRECTORY", "MORROW_RUST_ZIP_CRC32"];
  const prior = helperKeys.map(key => process.env[key]);
  try {
    for (const key of helperKeys) process.env[key] = "";
    for (const [i, fixture] of data.entries()) {
      const { text, hex, length, kind } = fixture;
      const bytes = length ? Buffer.alloc(length, 0x78) : hex !== undefined ? Buffer.from(hex, "hex") : Buffer.from(text);
      const expected = await observed(() => preview.parse(bytes, kind, new AbortController().signal));
      if (text === "AB") assert.deepEqual(expected.rows, [["AB"]]);
      if (text === clippedText) {
        assert.deepEqual(expected.rows, [[clippedPrefix + "\uD83E"]]);
        assert.equal(expected.rows[0][0].length, 4096);
        assert.equal(expected.shortened, true);
      }
      compare(`${kind} payload ${i}`, { op: "preview", ...fixture }, expected);
    }
  } finally {
    helperKeys.forEach((key, i) => { if (prior[i] === undefined) delete process.env[key]; else process.env[key] = prior[i]; });
  }
}

function filenames() {
  for (const [i, [original, stem, target, style = "posix"]] of [
    ["data.CSV", "整理.2026", "/picked/整理.2026.CSV"], ["data.CSV", "data.csv", "/picked/data.csv"],
    ["data.csv", "NUL", "/picked/NUL.csv"], ["data.csv", "COM¹ ", "/picked/COM¹ .csv"],
    ["data.csv", "\uFEFFfile", "/picked/file\u202e.csv"], ["data.csv", "leaf.", "relative.csv"],
    ["photo.圖", "圖".repeat(78), "/picked/" + "圖".repeat(78) + ".圖"],
    ["photo.圖", "圖".repeat(79), "/picked/" + "圖".repeat(79) + ".圖"],
    ["archive.tar.GZ", "copy", "C:\\picked\\copy.tar.GZ", "win32"],
    ["archive.tar.GZ", "copy", "C:copy.tar.GZ", "win32"],
    ["archive.tar.GZ", "copy", "\\\\server\\share\\copy.tar.GZ", "win32"],
    [".profile", "backup.txt", "/picked/backup.txt"], ["plain", "draft", "/picked/draft"],
    ["file.é\u0301", "draft", "/picked/draft.é\u0301"], ["file.csv\n", "draft", "/picked/draft"],
    [null, 42, "/picked/."], ["A.txt", "한글", "\\picked\\한글.txt\\", "win32"],
  ].entries()) {
    const paths = path[style];
    const basename = paths.basename(target), absolute = paths.isAbsolute(target);
    compare(`save as filename ${i}`, { op: "filename", original, stem, target, style }, {
      parts: filename.parts(original), proposed: filename.proposed(stem, original),
      native: absolute && filename.nativeSelection(basename, original), absolute, basename,
    });
  }
}

const entryIdentity = stat => Object.fromEntries(["dev", "ino", "birthtimeNs"].map(field => [field, String(stat[field])]));
const fileIdentity = stat => stat?.isFile() ? { ...entryIdentity(stat), mtimeNs: String(stat.mtimeNs),
  ctimeNs: String(stat.ctimeNs), size: String(stat.size) } : null;

async function saveLists(scratch) {
  const directory = path.join(scratch, "review");
  await fs.mkdir(directory);
  const real = await fs.realpath(directory);
  const names = ["Budget.csv", "É.txt"];
  for (const name of names) await fs.writeFile(path.join(directory, name), "existing");
  const existing = await fs.readdir(directory);
  const list = createAttachmentSaveList({ readBytes: async () => Buffer.from("fixture") });
  const sources = ["reports\\Budget.CSV", "../budget.csv", "D:note?.txt", "../..", "./CON.txt", "some/COM².txt",
    "PRN" + " ".repeat(150) + "suffix.pdf", "圖".repeat(70) + ".pdf", "e\u0301.txt", "a\u202eb.txt",
    "\uFEFF padded.txt. ", ".hidden", "x.123456789012345678", "σ.txt", "ς.TXT", 25].map((name, i) =>
    ({ accountId: "mailbox", emailId: "message", attachmentId: String(i), filename: name }));
  for (const [i, [selected, destination]] of [[sources, directory], [[], directory], [sources, "relative"],
    [[sources[0], sources[0]], directory], [[{ ...sources[0], attachmentId: 3 }], directory],
    [[{ ...sources[0], attachmentId: "😀".repeat(256) }], directory],
    [[{ ...sources[0], attachmentId: "😀".repeat(257) }], directory],
  ].entries()) {
    const expected = await observed(async () => {
      const review = await list.prepare(destination, selected.map(source => ({ ...source, assertCurrent() {} })));
      const targets = review.files.map(file => path.join(review.directory, file.filename));
      assert.ok(targets.every(target => path.dirname(target) === real));
      if (i === 0) {
        const outcome = await list.save(review);
        assert.ok(outcome.every(row => row.status === "saved"));
        assert.equal(await fs.readFile(path.join(real, names[0]), "utf8"), "existing");
        assert.deepEqual((await fs.readdir(real)).sort(), [...names, ...review.files.map(f => f.filename)].sort());
      }
      return { files: review.files, targets };
    });
    // The first fixture saves its files, so later reviews see that directory listing.
    compare(`save-list plan ${i}`, { op: "plan", directory: destination, sources: selected, real,
      existing: i ? (await fs.readdir(real)) : existing }, expected);
  }
  for (const leaf of ["leaf.txt", "nested/leaf.txt", "../leaf.txt", "nested\\leaf.txt", "C:leaf.txt", "/leaf.txt", "..", "CON.txt", "a\0.txt"]) {
    const expected = filename.nativeSelection(leaf, "original.txt") ? path.join(real, leaf) : null;
    compare(`reviewed path ${JSON.stringify(leaf)}`, { op: "reviewedTarget", directory: real, filename: leaf }, expected);
  }

  const moving = path.join(scratch, "reviewed-folder");
  await fs.mkdir(moving);
  const dirIdentity = async () => ({ real: await fs.realpath(moving), ...entryIdentity(await fs.stat(moving, { bigint: true })) });
  const reviewed = await dirIdentity();
  const [movingSource] = sources;
  const prepare = () => list.prepare(moving, [{ ...movingSource, assertCurrent() {} }]);
  const current = await dirIdentity();
  compare("reviewed folder still current", { op: "directory", reviewed, current }, (await list.save(await prepare()))[0].status === "saved");
  const plan = await prepare();
  await fs.rename(moving, moving + "-old");
  await fs.mkdir(moving);
  const [stale] = await list.save(plan);
  assert.equal(stale.status, "destination-changed");
  assert.deepEqual(await fs.readdir(moving), []);
  compare("reviewed folder replaced", { op: "directory", reviewed, current: await dirIdentity() }, false);

  const budget = [{ size: LIMITS.fileBytes + 1, actual: 0 }, { actual: 64 * MiB }, { actual: 63 * MiB },
    { actual: 2 * MiB }, { size: 0, actual: 0 }, { actual: 0 }, { size: "0", actual: 0 }];
  const backing = Buffer.alloc(64 * MiB), limits = new Map();
  const budgetList = createAttachmentSaveList({ readBytes: async ({ attachmentId }, { maxBytes }) => {
    limits.set(attachmentId, maxBytes);
    return backing.subarray(0, budget[Number(attachmentId)].actual);
  } });
  const budgetPlan = await budgetList.prepare(moving, budget.map(({ size }, i) =>
    ({ accountId: "mailbox", emailId: "message", attachmentId: String(i), filename: `file-${i}.txt`, size, assertCurrent() {} })));
  // A late collision exercises the read budget while avoiding writes of the large synthetic buffers.
  for (const row of budgetPlan.files) await fs.writeFile(path.join(moving, row.filename), "");
  const outcomes = await budgetList.save(budgetPlan);
  assert.deepEqual(outcomes.map(row => row.status), ["too-large", "collision", "collision", "too-large", "collision", "too-large", "too-large"]);
  compare("save-list declared and decoded byte budget", { op: "budget", sources: budget },
    outcomes.map(row => ({ limit: limits.get(row.attachmentId) ?? null, accepted: row.status === "collision" })));
}

async function locations(scratch) {
  const readerUrl = "file:///synthetic/reader/index.html";
  const url = `${readerUrl}?role=reader#message`;
  const base = { ownerUrl: url, frameUrl: url, mainFrame: true, destroyed: false, detached: false };
  const at = 12.5, expired = at + 300_000;
  for (const scenario of [
    { label: "frame and token validation, public receipt and one use", attempts: [
      { frame: { mainFrame: false } }, { wrongToken: true }, { extra: { path: "ignored" } }, { revealed: true }, {},
    ] },
    { label: "exact expiry consumes the receipt", attempts: [{ at: expired }, {}] },
    { label: "expires while awaiting metadata", attempts: [{ after: expired }, {}] },
    { label: "navigation while awaiting metadata", attempts: [{ navigateAfter: true }, {}] },
    { label: "metadata changed", modify: "append", attempts: [{}, {}] },
    { label: "same-size replacement", modify: "replace", attempts: [{}] },
    { label: "file missing", modify: "remove", attempts: [{}] },
    { label: "navigation before finish", navigateBeforeFinish: true },
    { label: "relative finish path", relative: true },
    { label: "directory evidence", directory: true },
    { label: "detached frame", frame: { detached: true } },
    { label: "different owner URL", frame: { ownerUrl: `${readerUrl}#different` } },
  ]) {
    const bytes = Buffer.from("synthetic bytes");
    const owner = new EventEmitter();
    const attachFrame = state => {
      const frame = { url: state.frameUrl, detached: state.detached };
      owner.mainFrame = state.mainFrame ? frame : {};
      owner.getURL = () => state.ownerUrl;
      owner.isDestroyed = () => state.destroyed;
      return frame;
    };
    const navigate = () => owner.emit("did-start-navigation", {}, url, false, true);
    let now = at;
    const store = createSavedAttachmentLocations({ now: () => now });
    const frame = { ...base, ...scenario.frame };
    const live = attachFrame(frame);
    const capture = store.capture(owner, live, readerUrl);
    const folder = await fs.mkdtemp(path.join(scratch, "receipt-"));
    const target = path.join(folder, "發票\u202e 01.txt");
    let stat, receipt = null;
    if (capture) {
      if (scenario.directory) { await fs.mkdir(target); stat = await fs.lstat(target, { bigint: true }); }
      else stat = await capture.write(target, bytes, true);
      if (scenario.navigateBeforeFinish) navigate();
      receipt = capture.finish(scenario.relative ? path.basename(target) : target, stat);
      if (receipt) {
        assert.deepEqual(Object.keys(receipt).sort(), ["expiresInMs", "filename", "token"]);
        assert.equal(receipt.filename, "發票� 01.txt");
      }
    }
    if (scenario.modify === "append") await fs.appendFile(target, "changed");
    if (scenario.modify === "replace") {
      await fs.rename(target, path.join(folder, "original.txt"));
      await fs.writeFile(target, bytes);
    }
    if (scenario.modify === "remove") await fs.unlink(target);
    const current = fileIdentity(await fs.lstat(target, { bigint: true }).catch(() => null));
    const attempts = [], steps = [];
    for (const attempt of scenario.attempts || []) {
      const state = { ...base, ...attempt.frame };
      now = attempt.at ?? at;
      const params = { token: attempt.wrongToken ? "different" : receipt.token, ...attempt.extra };
      const shown = [];
      const reveal = store.reveal(owner, attachFrame(state), readerUrl, params, file => shown.push(file));
      steps.push({ ...attempt, at: now, params, frame: state });
      if (attempt.navigateAfter) navigate();
      if (attempt.after !== undefined) now = attempt.after;
      const accepted = await reveal.then(result => result.revealed, error => {
        assert.match(error.message, /This save location is no longer available/);
        return false;
      });
      assert.equal(accepted, attempt.revealed === true);
      assert.deepEqual(shown, accepted ? [target] : []);
      attempts.push(accepted);
    }
    compare(`saved location ${scenario.label}`, { op: "location", readerUrl, frame, at, steps, current,
      target: scenario.relative ? path.basename(target) : target, token: receipt?.token || "unused",
      written: fileIdentity(stat), navigateBeforeFinish: scenario.navigateBeforeFinish },
    { captured: Boolean(capture), receipt, attempts });
  }
}

function bodyProgress() {
  const a = { id: "mailbox", generation: 2 }, b = { id: "other", busy: true };
  const identity = { id: "private-message", folderPath: "Inbox", uid: 1, uidValidity: 2, gmailId: null };
  const snapshot = (extra = {}, valid) => ({ action: "snapshot", input: { accounts: [a, b], ...extra }, valid });
  const queue = (source, generation = 2) => ({ action: "queue", accountId: a.id, source, generation });
  const finish = (token, result, value) => ({ action: "finish", token, result, identity: value });
  const target = (generation, valid) => ({ action: "target", accountId: a.id, generation, valid });
  const steps = [
    snapshot(), queue("private source"), snapshot(), queue("visible"), { action: "start", token: 2 },
    snapshot({ online: false, sleeping: true }), snapshot({ online: false }), { action: "start", token: 999 },
    finish(2, "done"), finish(1, "download-failed"), snapshot({ queued: [{ accountId: b.id, source: "visible" }], night: true, horizonDays: 180 }),
    queue("overnight"), finish(3, "incomplete", identity), snapshot(), target(2, true),
    queue("open"), finish(4, "done"), snapshot(), target(2, false), snapshot(),
    queue("visible"), finish(5, "incomplete", identity), snapshot({}, false),
    queue("visible"), finish(6, "source-limit"), snapshot(),
    snapshot({ accounts: [{ ...a, pausedUntil: 10_000 }, { ...b, needsConnection: true }] }),
    queue("private source", 3), finish(7, "private provider error"), snapshot(),
    snapshot({ accounts: [{ ...a, generation: 3 }] }), snapshot({ accounts: [] }),
    snapshot({ accounts: [{ ...a, generation: 3 }] }), { action: "changed" },
    queue("visible", 3), queue("open"), finish(8, "incomplete", identity), finish(9, "incomplete", { ...identity, id: "old-generation" }),
    target(3, true), target(2, true), snapshot({ accounts: [{ ...a, generation: 3 }] }),
    queue("open"), finish(10), snapshot(),
  ].map((step, i) => ({ at: i + 1001, ...step }));
  const startedAt = 1000;
  let now = startedAt, valid = true;
  const body = createBodyProgress({ now: () => now, validateIncomplete: () => valid });
  const { session } = body.snapshot({ accounts: [] });
  const expected = steps.map(step => {
    now = step.at;
    valid = step.valid !== false;
    switch (step.action) {
      case "queue": return body.queue(step.accountId, step.source, step.generation);
      case "start": body.start(step.token); return null;
      case "finish": body.finish(step.token, step.result, step.identity); return null;
      case "target": return body.incompleteTarget(step.accountId, step.generation);
      case "changed": body.changed(); return null;
      case "snapshot": {
        const value = body.snapshot(step.input);
        assert.doesNotMatch(JSON.stringify(value), /private|old-generation/);
        return value;
      }
    }
  });
  compare("body progress lifecycle, privacy and generation validation", { op: "body", session, startedAt, steps }, expected);
}

async function main() {
  const scratch = await fs.mkdtemp(path.join(os.tmpdir(), "morrow-attachment-parity-"));
  try {
    const build = run("cargo", ["build", "--locked", "--manifest-path", path.join(root, "rust/attachment-store/Cargo.toml"),
      "--target-dir", process.env.CARGO_TARGET_DIR || path.join(scratch, "target"), "--example", "parity", "--message-format=json-render-diagnostics"]);
    const artifact = build.trim().split("\n").map(line => JSON.parse(line))
      .find(row => row.reason === "compiler-artifact" && row.target.name === "parity" && row.executable);
    assert.ok(artifact, "Cargo did not report the parity executable");
    await keysAndRequests();
    await completedCache();
    await previews();
    filenames();
    await saveLists(scratch);
    await locations(scratch);
    bodyProgress();
    const actual = JSON.parse(run(artifact.executable, [], JSON.stringify(cases.map(row => row.request))));
    assert.equal(actual.length, cases.length);
    cases.forEach(({ label, expected }, i) => assert.deepEqual(actual[i], expected, label));
    run("cargo", ["test", "--locked", "--manifest-path", path.join(root, "rust/attachment-store/Cargo.toml"),
      "--target-dir", process.env.CARGO_TARGET_DIR || path.join(scratch, "target"), "ipc::tests"]);
    console.log(`Rust attachment store: ${cases.length} JS/Rust parity cases and 9-channel B2-2 IPC unit tests passed.`);
  } finally {
    await fs.rm(scratch, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });

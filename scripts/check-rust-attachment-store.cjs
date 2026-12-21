"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { EventEmitter } = require("node:events");
const fs = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const { LIMITS } = require("./fixtures/rust-parity/zip/attachment-cache");
const { createAttachmentSaveList } = require("./fixtures/rust-parity/zip/attachment-save-list");
const { createSavedAttachmentLocations } = require("./fixtures/rust-parity/zip/saved-attachment-location");
const filename = require("../shared/attachment-filename");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests: pureRequests, expected: pureExpected } = loadParityFixture("attachment-store-pure.json.gz");

const root = path.resolve(__dirname, "..");
const MiB = 1024 * 1024;
const cases = [];
const compare = (label, request, expected) => cases.push({ label, request, expected });

function run(command, args, input) {
  const result = spawnSync(command, args, { encoding: "utf8", input, timeout: 90_000, maxBuffer: 16 * MiB });
  assert.ifError(result.error);
  assert.equal(result.status, 0, [result.stdout, result.stderr].filter(Boolean).join("\n"));
  return result.stdout;
}

async function observed(action) {
  try { return await action(); }
  catch (error) { return { error: { code: error.code || "attachment", message: error.message } }; }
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
        assert.equal(receipt.filename, "發票\uFFFD 01.txt");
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

function filenameParity() {
  for (const [original, stem, target, expectedProposed, expectedNative] of [
    ["release-v1.0.0", "release-v1.0", "/picked/release-v1.0.0", "release-v1.0.0", true],
    ["release-v1.0.0", "release-v2.0", "/picked/release-v2.0.0", "release-v2.0.0", true],
    ["report.2026.04.04", "report.2026.04", "/picked/report.2026.04.04", "report.2026.04.04", true],
    ["invoice.pdf.pdf", "invoice.pdf", "/picked/invoice.pdf.pdf", "invoice.pdf.pdf", true],
    ["invoice.pdf.pdf", "copy.PDF", "/picked/copy.PDF.pdf", "copy.PDF.pdf", true],
    ["archive.tar.gz.tar.gz", "archive.tar.gz", "/picked/archive.tar.gz.tar.gz", "archive.tar.gz.tar.gz", true],
    ["data.CSV", "data.csv", "/picked/data.csv.CSV", "", false],
    ["invoice.pdf.pdf", "CON.pdf", "/picked/CON.pdf.pdf", "", false],
    ["invoice.pdf.pdf", "invoice.pdf", "/picked/invoice.pdf.PDF", "invoice.pdf.pdf", false],
    ["2026.報表", "2026.報表", "/picked/2026.報表", "2026.報表", true],
    ["2026.報表", "2026.財務報表", "/picked/2026.財務報表", "2026.財務報表", true],
    ["2026.報表", "2026.報表.exe", "/picked/2026.報表.exe", "", false],
    ["2026.01.報表", "2026.01.報表", "/picked/2026.01.報表", "2026.01.報表", true],
    ["会議.メモ", "会議.メモ", "/picked/会議.メモ", "会議.メモ", true],
    ["2026.보고서", "2026.보고서", "/picked/2026.보고서", "2026.보고서", true],
    ["2026.報表v2", "2026.報表v2", "/picked/2026.報表v2", "2026.報表v2", true],
    ["報告.xlsx", "2026.報告", "/picked/2026.報告.xlsx", "2026.報告.xlsx", true],
    ["2026.報表.pdf", "2026.新報表", "/picked/2026.新報表.pdf", "2026.新報表.pdf", true],
    ["backup.7z", "2026.backup", "/picked/2026.backup.7z", "2026.backup.7z", true],
    ["photo.pdf", "圖".repeat(78), `/picked/${"圖".repeat(78)}.pdf`, `${"圖".repeat(78)}.pdf`, true],
    ["photo.pdf", "圖".repeat(79), `/picked/${"圖".repeat(79)}.pdf`, "", false],
  ]) {
    const basename = path.posix.basename(target);
    const parts = filename.parts(original);
    const proposed = filename.proposed(stem, original);
    const native = path.posix.isAbsolute(target) && filename.nativeSelection(basename, original);
    assert.equal(proposed, expectedProposed, `JS proposed(${stem}, ${original})`);
    assert.equal(native, expectedNative, `JS nativeSelection(${basename}, ${original})`);
    compare(`filename parity ${original} <- ${stem} -> ${target}`,
      { op: "filename", original, stem, target, style: "posix" },
      { parts, proposed, native, absolute: path.posix.isAbsolute(target), basename });
  }
}

async function main() {
  const scratch = await fs.mkdtemp(path.join(os.tmpdir(), "morrow-attachment-parity-"));
  try {
    const build = run("cargo", ["build", "--locked", "--manifest-path", path.join(root, "rust/attachment-store/Cargo.toml"),
      "--target-dir", process.env.CARGO_TARGET_DIR || path.join(scratch, "target"), "--example", "parity", "--message-format=json-render-diagnostics"]);
    const artifact = build.trim().split("\n").map(line => JSON.parse(line))
      .find(row => row.reason === "compiler-artifact" && row.target.name === "parity" && row.executable);
    assert.ok(artifact, "Cargo did not report the parity executable");
    for (let i = 0; i < pureRequests.length; i++) {
      compare(`pure fixture ${i + 1} (${pureRequests[i].op})`, pureRequests[i], pureExpected[i]);
    }
    filenameParity();
    await saveLists(scratch);
    await locations(scratch);
    const actual = JSON.parse(run(artifact.executable, [], JSON.stringify(cases.map(row => row.request))));
    assert.equal(actual.length, cases.length);
    cases.forEach(({ label, expected }, i) => assert.deepEqual(actual[i], expected, label));
    run("cargo", ["test", "--locked", "--manifest-path", path.join(root, "rust/attachment-store/Cargo.toml"),
      "--target-dir", process.env.CARGO_TARGET_DIR || path.join(scratch, "target")]);
    console.log(`Rust attachment store: ${cases.length} parity cases and crate unit tests passed.`);
  } finally {
    await fs.rm(scratch, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });

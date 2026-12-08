"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const { resolve } = require("node:path");
const { crc32, unzipFiles, zipFiles } = require("./fixtures/rust-parity/zip/zip-bytes");
const { createZipQueue } = require("./fixtures/rust-parity/zip/zip-worker");
const rust = require("./fixtures/rust-parity/zip/zip-worker-rust");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const root = resolve(__dirname, "..");
const targetDir = resolveTargetDir(root, "rust/zip-archive");
const executable = resolve(process.argv[2] || resolve(targetDir, "release", `morrow-zip-archive${process.platform === "win32" ? ".exe" : ""}`));
if (!process.argv[2] && !fs.existsSync(executable)) {
  const build = spawnSync("cargo", ["build", "--release", "--locked", "--manifest-path", resolve(root, "rust/zip-archive/Cargo.toml"), "--target-dir", targetDir], {
    encoding: "utf8",
    timeout: 120_000,
  });
  assert.ifError(build.error);
  assert.equal(build.status, 0, build.stderr);
}
const files = [
  { name: "../報表.txt", data: Buffer.from("123456789") },
  { name: "folder\\REPORT.txt", data: Buffer.alloc(128 * 1024, 65) },
  { name: "report.TXT", data: Buffer.from([0, 1, 255]) },
  { name: "../..", data: Buffer.alloc(0) },
];

function entriesAndCrc(archive) {
  let cursor = archive.readUInt32LE(archive.length - 6);
  return unzipFiles(archive).map(({ name, data }) => {
    const expected = archive.readUInt32LE(cursor + 16);
    const local = archive.readUInt32LE(cursor + 42);
    assert.equal(archive.readUInt32LE(local + 14), expected);
    assert.equal(expected, crc32(data));
    cursor += 46 + archive.readUInt16LE(cursor + 28) + archive.readUInt16LE(cursor + 30) + archive.readUInt16LE(cursor + 32);
    return { name, data };
  });
}

async function check() {
  const legacy = await createZipQueue().zip(files);
  const progress = [];
  const native = await rust.zipFilesAsync(files, { executable, onProgress: item => progress.push(item) });
  const expected = entriesAndCrc(legacy);
  assert.equal(crc32(expected[0].data), 0xcbf43926);
  assert.deepEqual(expected.map(file => file.name), ["報表.txt", "REPORT.txt", "report-2.TXT", "attachment"]);
  assert.deepEqual(entriesAndCrc(native), expected);
  assert.deepEqual(progress.map(item => item.completed), [1, 2, 3, 4]);

  const readProgress = [];
  assert.deepEqual(await rust.unzipFilesAsync(legacy, { executable, onProgress: item => readProgress.push(item) }), expected);
  assert.deepEqual(readProgress, progress);
  assert.deepEqual(await rust.unzipFilesAsync(native, { executable }), expected);
  assert.deepEqual(await rust.unzipFilesAsync(await rust.zipFilesAsync([], { executable }), { executable }), []);

  const reserved = await rust.zipFilesAsync([{ name: "CON.txt", data: files[0].data }], { executable });
  assert.deepEqual((await rust.unzipFilesAsync(reserved, { executable })).map(file => file.name), ["_CON.txt"]);

  const multiEmlBatch = [
    { name: "1 - Q4 報表.eml", data: Buffer.from("From: a@b\r\nSubject: Q4\r\n\r\nBody") },
    { name: "1 - q4 報表.eml", data: Buffer.from("From: c@d\r\nSubject: Q4-2\r\n\r\nBody2") },
    { name: "../nul.eml", data: Buffer.from("From: e@f\r\nSubject: Reserved\r\n\r\nBody3") },
  ];
  const packedMulti = await rust.zipFilesAsync(multiEmlBatch, { executable });
  assert.deepEqual(
    (await rust.unzipFilesAsync(packedMulti, { executable })).map(file => file.name),
    ["1 - Q4 報表.eml", "1 - q4 報表-2.eml", "_nul.eml"],
  );

  const damaged = Buffer.from(native);
  const central = damaged.readUInt32LE(damaged.length - 6);
  damaged.writeUInt32LE(0, central + 46 + damaged.readUInt16LE(central + 28)
    + damaged.readUInt16LE(central + 30) + damaged.readUInt16LE(central + 32) + 16);
  const unsafe = zipFiles([{ name: "safe.txt", data: files[0].data }]);
  Buffer.from("../a.txt").copy(unsafe, unsafe.readUInt32LE(unsafe.length - 6) + 46);
  const expanded = Buffer.from(legacy);
  expanded.writeUInt32LE(64 * 1024 * 1024 + 1, expanded.readUInt32LE(expanded.length - 6) + 24);
  for (const invalid of [damaged, unsafe, legacy.subarray(0, 30)]) {
    await assert.rejects(rust.unzipFilesAsync(invalid, { executable }), { code: "invalid-zip" });
  }
  await assert.rejects(rust.unzipFilesAsync(expanded, { executable }), { code: "too-large" });

  for (const mode of ["export", "import"]) {
    const abort = new AbortController();
    const options = { executable, signal: abort.signal, onProgress: () => abort.abort() };
    await assert.rejects(mode === "export" ? rust.zipFilesAsync(files, options) : rust.unzipFilesAsync(legacy, options),
      { code: "cancelled" });
    assert.deepEqual(await rust.unzipFilesAsync(legacy, { executable }), expected, "helper slot released after cancellation");
  }

  const abort = new AbortController();
  abort.abort();
  await assert.rejects(rust.zipFilesAsync(files, { executable, signal: abort.signal }), { code: "cancelled" });

  const busy = rust.unzipFilesAsync(legacy, { executable });
  await assert.rejects(rust.unzipFilesAsync(legacy, { executable }), { code: "zip-busy" });
  assert.deepEqual(await busy, expected);

  const missing = executable + ".missing";
  const nameAtLimit = { name: "é".repeat(2048), data: Buffer.alloc(0) };
  const longName = { ...nameAtLimit, name: nameAtLimit.name + "a" };
  const atLimit = await rust.zipFilesAsync([nameAtLimit], { executable });
  assert.equal((await rust.unzipFilesAsync(atLimit, { executable }))[0].name, "é".repeat(120));
  await assert.rejects(rust.zipFilesAsync([...files, longName], { executable }), { code: "too-large" });
  assert.deepEqual(entriesAndCrc(await rust.zipFilesAsync([longName], { executable: missing })),
    entriesAndCrc(zipFiles([longName])));
  assert.deepEqual(entriesAndCrc(await rust.zipFilesAsync(files, { executable: missing })), expected);
  assert.deepEqual(entriesAndCrc(await rust.zipFilesAsync(files, { executable: "" })), expected);
  await assert.rejects(rust.unzipFilesAsync(legacy, { executable: missing }), { code: "zip-unavailable" });
  console.log("Rust ZIP archive: JS content/name/CRC parity, import limits, cancel/recovery and export fallback passed.");
}

check().catch(error => { console.error(error); process.exitCode = 1; });

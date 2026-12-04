// Run with an absolute MORROW_RUST_ZIP_CRC32 pointing to the built helper.
"use strict";

const assert = require("node:assert/strict");
const path = require("node:path");
const { zipChecksums } = require("../host/mail/zip-rust");
const { crc32, zipFiles, zipFilesAsync } = require("../host/mail/zip-bytes");

const files = [
  { name: "報告.txt", data: Buffer.from("123456789") },
  { name: "報告.txt", data: Buffer.alloc(0) },
  { name: "../binary.dat", data: Buffer.from(Array.from({ length: 99_997 }, (_, i) => (i * 29) & 255)) },
];

function legacyArchiveFor(actual) {
  const time = actual.readUInt16LE(10), day = actual.readUInt16LE(12);
  const stamp = new Date(1980 + (day >> 9), ((day >> 5) & 15) - 1, day & 31,
    time >> 11, (time >> 5) & 63, (time & 31) * 2);
  return zipFiles(files, stamp);
}

(async () => {
  const executable = process.env.MORROW_RUST_ZIP_CRC32;
  assert(executable && path.isAbsolute(executable), "Set MORROW_RUST_ZIP_CRC32 to the built helper");
  assert.deepEqual(await zipChecksums(files), files.map(file => crc32(file.data)));
  const native = await zipFilesAsync(files);
  assert.deepEqual(native, legacyArchiveFor(native));

  process.env.MORROW_RUST_ZIP_CRC32 = path.join(executable, "missing");
  assert.equal(await zipChecksums(files), undefined);
  const fallback = await zipFilesAsync(files);
  assert.deepEqual(fallback, legacyArchiveFor(fallback));

  process.env.MORROW_RUST_ZIP_CRC32 = executable;
  const controller = new AbortController();
  const cancelled = zipFilesAsync(files, { signal: controller.signal });
  controller.abort();
  await assert.rejects(cancelled, { code: "cancelled" });
  const next = await zipFilesAsync(files);
  assert.deepEqual(next, legacyArchiveFor(next));
  console.log("ZIP Rust worker: exact archive parity, missing-helper fallback and cancellation passed.");
})().catch(error => { console.error(error); process.exitCode = 1; });

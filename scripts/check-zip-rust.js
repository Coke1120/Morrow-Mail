// Run with an absolute MORROW_RUST_ZIP_CRC32 pointing to the built helper.
"use strict";

const assert = require("node:assert/strict");
const path = require("node:path");
const { execFileSync } = require("node:child_process");
const { setTimeout: delay } = require("node:timers/promises");
const { Worker } = require("node:worker_threads");
const { createZipQueue } = require("../host/mail/zip-worker");
const { zipChecksums } = require("../host/mail/zip-rust");
const { crc32, zipFiles, zipFilesAsync, unzipFiles } = require("../host/mail/zip-bytes");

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

// macOS ps exposes subsecond CPU time for directly observing the real helper.
async function cancelWhileChecksumming(executable) {
  let pid;
  class ObservedWorker extends Worker {
    constructor(...args) {
      if (pid) assert.throws(() => process.kill(pid, 0), { code: "ESRCH" }, "old helper reaped before next worker");
      super(...args);
    }
  }
  const queue = createZipQueue({ WorkerClass: ObservedWorker });
  const controller = new AbortController();
  const payload = Buffer.alloc(32 * 1024 * 1024, 0x5a);
  const task = queue.zip([{ name: "one", data: payload }, { name: "two", data: payload }],
    { signal: controller.signal });
  task.catch(() => {});
  const deadline = Date.now() + 4000;
  try {
    while (!pid && Date.now() < deadline) {
      const listing = execFileSync("/bin/ps", ["-ax", "-o", "pid=,ppid=,time=,state=,comm="], { encoding: "utf8" });
      for (const line of listing.split("\n")) {
        const [, id, ppid, cpu, state, command] = line.match(/^\s*(\d+)\s+(\d+)\s+(\S+)\s+(\S+)\s+(.+)$/) || [];
        if (Number(ppid) !== process.pid || command !== executable || state.startsWith("Z")
            || !cpu.split(":").some(part => Number(part) > 0)) continue;
        try {
          // Keep this verified test child alive until cancellation reaches it.
          process.kill(Number(id), "SIGSTOP");
          pid = Number(id);
        } catch (error) {
          if (error.code !== "ESRCH") throw error;
        }
        break;
      }
      if (!pid) await delay(5);
    }
    assert.ok(pid, "observed CPU time in the real Rust checksum helper");
    controller.abort();
    await assert.rejects(task, { code: "cancelled" });
    assert.equal(queue.stats().active, 1, "aborted worker retains ownership while reaping");
    const next = await queue.zip(files);
    assert.deepEqual(next, legacyArchiveFor(next));
    assert.deepEqual(unzipFiles(next).map(file => file.data), files.map(file => file.data));
    assert.throws(() => process.kill(pid, 0), { code: "ESRCH" });
    pid = undefined;
  } finally {
    controller.abort();
    if (pid) {
      try { process.kill(pid, "SIGKILL"); } catch (error) { if (error.code !== "ESRCH") throw error; }
    }
  }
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
  if (process.platform === "darwin") {
    await cancelWhileChecksumming(executable);
    console.log("ZIP Rust worker: active helper reaped before next archive, which unzipped correctly.");
  }
  console.log("ZIP Rust worker: exact archive parity, missing-helper fallback and cancellation passed.");
})().catch(error => { console.error(error); process.exitCode = 1; });

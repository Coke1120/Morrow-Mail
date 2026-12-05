"use strict";

const { execFile } = require("node:child_process");
const { isAbsolute } = require("node:path");
const { pipeline } = require("node:stream/promises");
const { cancelled, LIMITS } = require("./mail/attachment-cache");
const { zipFilesAsync: legacyZip } = require("./mail/zip-worker");

const MAX_ENTRIES = 65535;
const MAX_WIRE = 192 * 1024 * 1024;
const MAX_NAME = 4096;
let active = false;

const fail = (code, message) => Object.assign(new Error(message), { code });
const tooLarge = () => fail("too-large", "These files exceed the combined download limit. Save them separately.");
const invalid = () => fail("invalid-zip", "ZIP archive is invalid or contains unsupported entries.");
const unavailable = () => fail("zip-unavailable", "The Rust ZIP helper is unavailable.");

function word(value) {
  const bytes = Buffer.alloc(4);
  bytes.writeUInt32LE(value);
  return bytes;
}

function isHelper(executable) {
  return typeof executable === "string" && isAbsolute(executable);
}

function progressReporter(onProgress, signal) {
  let last = 0;
  return (completed, total) => {
    if (completed <= last || completed > total || total > MAX_ENTRIES || signal?.aborted) return;
    last = completed;
    try { onProgress?.({ completed, total }); } catch { /* Observers do not own the archive job. */ }
  };
}

async function runHelper(executable, mode, input, signal, report) {
  if (signal?.aborted) throw cancelled();
  if (active) throw fail("zip-busy", "Another Rust ZIP archive is being processed. Try again shortly.");
  active = true;
  let child;
  const stop = () => child?.kill("SIGKILL");
  try {
    let finish;
    const result = new Promise(resolve => { finish = resolve; });
    try {
      child = execFile(executable, [mode], {
        encoding: "buffer", maxBuffer: MAX_WIRE, timeout: 30_000, killSignal: "SIGKILL", windowsHide: true,
      }, (error, stdout) => finish({ error, stdout }));
    } catch {
      throw unavailable();
    }
    let pending = "";
    child.stderr.setEncoding("utf8").on("data", chunk => {
      const lines = (pending + chunk).split("\n");
      pending = lines.pop().slice(-32);
      for (const line of lines) {
        const match = /^(\d{1,5}) (\d{1,5})$/.exec(line);
        if (match) report(Number(match[1]), Number(match[2]));
      }
    });

    signal?.addEventListener("abort", stop, { once: true });
    if (signal?.aborted) stop();
    const [{ error, stdout }, sent] = await Promise.all([
      result, pipeline(input, child.stdin).then(() => true, () => false),
    ]);
    if (signal?.aborted) throw cancelled();
    if (error?.code === 2) throw invalid();
    if (error?.code === 3) throw tooLarge();
    if (error || !sent) throw unavailable();
    return stdout;
  } finally {
    signal?.removeEventListener("abort", stop);
    active = false;
  }
}

async function zipFilesAsync(files, {
  executable = process.env.MORROW_RUST_ZIP_ARCHIVE, onProgress, signal,
} = {}) {
  if (signal?.aborted) throw cancelled();
  if (!Array.isArray(files) || files.length > MAX_ENTRIES || files.some(file => !(file?.data instanceof Uint8Array))) {
    throw new Error("ZIP preparation requires attachment bytes.");
  }
  const size = files.reduce((sum, { data }) => sum + data.byteLength, 0);
  if (size > LIMITS.zipBytes || files.some(({ data }) => data.byteLength > LIMITS.fileBytes)) throw tooLarge();

  const report = progressReporter(onProgress, signal);
  const names = isHelper(executable) && files.map(file => String(file.name || ""));
  if (names) {
    const d = new Date();
    const date = ((Math.min(2107, Math.max(1980, d.getFullYear())) - 1980) << 9)
      | ((d.getMonth() + 1) << 5) | d.getDate();
    const time = (d.getHours() << 11) | (d.getMinutes() << 5) | Math.floor(d.getSeconds() / 2);
    function* frames() {
      yield word(((date << 16) | time) >>> 0);
      yield word(files.length);
      for (const [index, { data }] of files.entries()) {
        const name = names[index];
        const length = Buffer.byteLength(name);
        yield word(length);
        // The helper rejects the length without needing the oversized name bytes.
        if (length > MAX_NAME) return;
        yield Buffer.from(name);
        yield word(data.byteLength);
        yield data;
      }
    }
    try {
      const archive = await runHelper(executable, "export", frames(), signal, report);
      if (archive.length < 22 || archive.readUInt32LE(archive.length - 22) !== 0x06054b50
        || archive.readUInt16LE(archive.length - 12) !== files.length
        || archive.readUInt16LE(archive.length - 2) !== 0) throw unavailable();
      return archive;
    } catch (error) {
      if (error.code !== "zip-unavailable") throw error;
    }
  }
  const archive = await legacyZip(files, { signal });
  report(files.length, files.length);
  if (signal?.aborted) throw cancelled();
  return archive;
}

async function unzipFilesAsync(data, {
  executable = process.env.MORROW_RUST_ZIP_ARCHIVE, onProgress, signal,
} = {}) {
  if (signal?.aborted) throw cancelled();
  if (!(data instanceof Uint8Array)) throw invalid();
  if (data.byteLength > MAX_WIRE) throw tooLarge();
  if (!isHelper(executable)) throw unavailable();
  const reply = await runHelper(executable, "import", [data], signal, progressReporter(onProgress, signal));
  let cursor = 0;
  function integer() {
    if (cursor + 4 > reply.length) throw unavailable();
    const value = reply.readUInt32LE(cursor);
    cursor += 4;
    return value;
  }
  function bytes(limit) {
    const length = integer();
    if (length > limit || cursor + length > reply.length) throw unavailable();
    const result = reply.subarray(cursor, cursor + length);
    cursor += length;
    return result;
  }
  const count = integer();
  if (count > MAX_ENTRIES) throw unavailable();
  const files = [];
  let remaining = LIMITS.zipBytes;
  for (let index = 0; index < count; index += 1) {
    const name = bytes(MAX_NAME).toString("utf8");
    const data = bytes(Math.min(remaining, LIMITS.fileBytes));
    remaining -= data.length;
    files.push({ name, data });
  }
  if (cursor !== reply.length) throw unavailable();
  return files;
}

module.exports = { zipFilesAsync, unzipFilesAsync };

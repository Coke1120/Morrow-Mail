"use strict";

const { Worker, isMainThread, parentPort, workerData } = require("node:worker_threads");
const { execFile } = require("node:child_process");
const { statSync } = require("node:fs");
const { isAbsolute, join } = require("node:path");
const { pipeline } = require("node:stream/promises");
const kind = require("../../shared/attachment-data-kind");
const { crc32 } = require("./zip-bytes");
const { zipChecksums } = require("./zip-rust");
const maxBytes = type => (type === "zip" ? 16 : 1) * 1024 * 1024;
const ROWS = 100;
const COLUMNS = 32;
const CELL = 4096;
const ENTRIES = 250;
const utf8 = new TextDecoder("utf-8", { fatal: true });
const zipPathUtf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const invalidTable = "This file is not a supported UTF-8 table.";
const invalidZip = "This ZIP directory is missing or malformed.";
const unsupportedZip = "Encrypted, split and ZIP64 archives cannot be previewed.";
const entryLimit = "This ZIP exceeds the preview limit of 250 entries or 1 MiB of directory metadata.";
const previewTimeout = "The attachment preview did not finish. Try again.";
const zipErrors = new Set([invalidZip, unsupportedZip, entryLimit]);
const PREVIEW_MS = 4000;
const ZIP_HELPER_MS = 200;
// JSON escapes can use six bytes per byte of directory metadata, plus the entry envelopes.
const ZIP_REPLY_BYTES = 6 * 1024 * 1024 + ENTRIES * 64;
const invalid = message => Object.assign(new Error(message), { code: "invalid-data-preview" });
const tooLarge = type => Object.assign(new Error(
  `This file exceeds the ${maxBytes(type) / 1024 / 1024} MiB preview limit.`), { code: "too-large" });

function table(raw, type) {
  let text;
  try { text = utf8.decode(raw); }
  catch { throw invalid(invalidTable); }
  if (text.includes("\0")) throw invalid(invalidTable);
  const delimiter = type === "tsv" ? "\t" : ",";
  const rows = [];
  let total = 0, columns = 0, shortened = false, cursor = 0;
  const lineEnd = char => char === "\r" || char === "\n";
  while (cursor < text.length) {
    const row = [];
    let fields = 0;
    while (true) {
      const keep = total < ROWS && fields < COLUMNS;
      let length = 0, value = "";
      const add = (start, end) => {
        if (!keep) return;
        value += text.slice(start, Math.min(start + Math.max(0, CELL - length), end));
        length += end - start;
      };
      if (text[cursor] === '"') {
        let start = ++cursor;
        while (true) {
          const quote = text.indexOf('"', start);
          if (quote === -1) throw invalid(invalidTable);
          if (text[quote + 1] !== '"') {
            add(start, quote);
            cursor = quote + 1;
            break;
          }
          add(start, quote + 1);
          start = quote + 2;
        }
        if (cursor < text.length && text[cursor] !== delimiter && !lineEnd(text[cursor])) throw invalid(invalidTable);
      } else {
        const start = cursor;
        while (cursor < text.length && text[cursor] !== delimiter && !lineEnd(text[cursor])) {
          if (text[cursor] === '"') throw invalid(invalidTable);
          cursor += 1;
        }
        add(start, cursor);
      }
      if (keep) {
        row.push(value);
        if (length > CELL) shortened = true;
      }
      fields += 1;
      if (text[cursor] !== delimiter) break;
      cursor += 1;
    }
    if (total < ROWS) {
      rows.push(row);
      if (fields > COLUMNS) shortened = true;
    }
    columns = Math.max(columns, row.length);
    total += 1;
    if (text[cursor] === "\r" && text[cursor + 1] === "\n") cursor += 1;
    if (cursor < text.length) cursor += 1;
  }
  return { type, rows, total, columns, shortened };
}

function* unicodeZipFields(extra) {
  for (let cursor = 0; cursor + 4 <= extra.length;) {
    const id = extra.readUInt16LE(cursor);
    const length = extra.readUInt16LE(cursor + 2);
    const start = cursor + 4;
    cursor = start + length;
    if (cursor > extra.length) break;
    if (id !== 0x7075 || length <= 5 || extra[start] !== 1) continue;
    yield { crc: extra.readUInt32LE(start + 1), path: extra.subarray(start + 5, cursor) };
  }
}

function unicodeZipPath(extra, nameBytes, nameCrc) {
  for (const field of unicodeZipFields(extra)) {
    nameCrc ??= crc32(nameBytes);
    if (field.crc !== nameCrc) continue;
    try {
      const path = zipPathUtf8.decode(field.path);
      if (!path.startsWith("\uFEFF") && !path.includes("\0")) return path;
    } catch {
      // Invalid Unicode metadata does not invalidate the original entry name.
    }
  }
  return null;
}

function* directoryEntries(raw) {
  let end = raw.length - 22;
  const first = Math.max(0, end - 65535);
  while (end >= first && (raw.readUInt32LE(end) !== 0x06054b50 || end + 22 + raw.readUInt16LE(end + 20) !== raw.length)) end -= 1;
  if (end < first) throw invalid(invalidZip);
  const total = raw.readUInt16LE(end + 10);
  const size = raw.readUInt32LE(end + 12);
  const start = raw.readUInt32LE(end + 16);
  if (raw.readUInt32LE(end + 4) !== 0 || raw.readUInt16LE(end + 8) !== total
      || total === 0xffff || size === 0xffffffff || start === 0xffffffff) throw invalid(unsupportedZip);
  if (total > ENTRIES || size > 1024 * 1024) throw invalid(entryLimit);
  if (start + size !== end) throw invalid(invalidZip);
  let cursor = start;
  for (let i = 0; i < total; i += 1) {
    if (cursor + 46 > end || raw.readUInt32LE(cursor) !== 0x02014b50) throw invalid(invalidZip);
    const flags = raw.readUInt16LE(cursor + 8);
    const compressed = raw.readUInt32LE(cursor + 20);
    const bytes = raw.readUInt32LE(cursor + 24);
    const nameLength = raw.readUInt16LE(cursor + 28);
    const disk = raw.readUInt16LE(cursor + 34);
    const local = raw.readUInt32LE(cursor + 42);
    const nameStart = cursor + 46;
    const extraStart = nameStart + nameLength;
    const extraEnd = extraStart + raw.readUInt16LE(cursor + 30);
    const next = extraEnd + raw.readUInt16LE(cursor + 32);
    if (flags & 0x2041 || disk || bytes === 0xffffffff || compressed === 0xffffffff || local === 0xffffffff) {
      throw invalid(unsupportedZip);
    }
    if (!nameLength || next > end || local + 30 + compressed > start) throw invalid(invalidZip);
    yield { nameBytes: raw.subarray(nameStart, extraStart), flags, bytes,
      extra: raw.subarray(extraStart, extraEnd) };
    cursor = next;
  }
  if (cursor !== end) throw invalid(invalidZip);
}

function directoryEntry({ nameBytes, flags, bytes, extra }, checksum) {
  const unicodeName = unicodeZipPath(extra, nameBytes, checksum);
  let name;
  try { name = unicodeName ?? (flags & 0x800 ? utf8.decode(nameBytes) : require("iconv-lite").decode(nameBytes, "cp437")); }
  catch { throw invalid(invalidZip); }
  if (!name || name.includes("\0")) throw invalid(invalidZip);
  return { name, bytes };
}

async function directory(raw, useHelper) {
  const source = directoryEntries(raw);
  if (!useHelper) return { type: "zip", entries: Array.from(source, entry => directoryEntry(entry)) };

  const entries = [];
  try {
    for (const entry of source) entries.push(entry);
  } catch (error) {
    // An earlier invalid name takes precedence over a later structure error.
    for (const entry of entries) directoryEntry(entry);
    throw error;
  }
  const names = [];
  for (const entry of entries) {
    if (unicodeZipFields(entry.extra).next().done) continue;
    entry.checksumIndex = names.length;
    names.push(Uint8Array.from(entry.nameBytes));
  }
  const checksums = names.length ? await new Promise(resolve => {
    parentPort.once("message", resolve);
    parentPort.postMessage({ names }, names.map(name => name.buffer));
  }) : undefined;
  return { type: "zip", entries: entries.map(entry =>
    directoryEntry(entry, checksums?.[entry.checksumIndex])) };
}

function zipDirectoryExecutable() {
  const configured = process.env.MORROW_RUST_ZIP_DIRECTORY;
  if (configured !== undefined) return isAbsolute(configured) ? configured : undefined;
  if (!process.versions.electron || !isAbsolute(process.resourcesPath || "") || !require("electron").app.isPackaged) return;

  const name = process.platform === "win32" ? "morrow-zip-directory.exe" : "morrow-zip-directory";
  const bundled = join(process.resourcesPath, "morrow-rust", name);
  try {
    if (statSync(bundled, { throwIfNoEntry: false })?.isFile()) return bundled;
  } catch {
    // An inaccessible bundled helper leaves the JavaScript parser in charge.
  }
}

async function rustDirectory(raw, executable, signal) {
  let child;
  const response = new Promise((resolve, reject) => {
    child = execFile(executable, [], {
      env: {}, encoding: "buffer", maxBuffer: ZIP_REPLY_BYTES,
      timeout: ZIP_HELPER_MS, killSignal: "SIGKILL", windowsHide: true,
    }, (error, stdout) => error ? reject(error) : resolve(stdout));
  });
  const closed = child && new Promise(resolve => child.once("close", resolve));
  const stop = () => child?.kill("SIGKILL");
  signal.addEventListener("abort", stop, { once: true });
  try {
    const [written, read] = await Promise.allSettled([
      child && pipeline([raw], child.stdin, { signal }), response, closed,
    ]);
    if (signal.aborted || !child || written.status !== "fulfilled" || read.status !== "fulfilled") return;
    const reply = JSON.parse(zipPathUtf8.decode(read.value));
    if (!reply || typeof reply !== "object") return;
    if (Object.keys(reply).length === 1 && zipErrors.has(reply.error)) return reply;
    if (Object.keys(reply).length === 2 && reply.type === "zip" && Array.isArray(reply.entries) &&
        reply.entries.length <= ENTRIES && reply.entries.every(entry =>
          entry && typeof entry === "object" && Object.keys(entry).length === 2 &&
          typeof entry.name === "string" && entry.name.length > 0 && entry.name.length <= 0xffff &&
          entry.name.isWellFormed() && !entry.name.includes("\0") &&
          Number.isInteger(entry.bytes) && entry.bytes >= 0 && entry.bytes < 0xffffffff)) return reply;
  } catch {
    // A bad helper response leaves the JavaScript parser in charge.
  } finally {
    signal.removeEventListener("abort", stop);
  }
}

async function parseInWorker(raw, type, signal, deadline) {
  const data = Uint8Array.from(raw);
  const executable = type === "zip" ? process.env.MORROW_RUST_ZIP_CRC32 : "";
  const useHelper = Boolean(executable && isAbsolute(executable));
  const worker = new Worker(__filename, { workerData: { data, type, useHelper }, transferList: [data.buffer],
    resourceLimits: { maxOldGenerationSizeMb: 64, stackSizeMb: 4 } });
  const helper = new AbortController();
  let checksums;
  let finished = false;
  try {
    return await new Promise((resolve, reject) => {
      const stopped = () => reject(invalid(previewTimeout));
      const timer = setTimeout(stopped, deadline === undefined ? PREVIEW_MS : Math.max(0, deadline - performance.now()));
      const abort = () => reject(signal.reason);
      worker.on("message", result => {
        if (useHelper && result.names) {
          if (checksums) return;
          // The worker only sends names from a validated, at most 1 MiB directory.
          const helperTimer = setTimeout(() => helper.abort(), 200);
          checksums = zipChecksums(result.names.map(data => ({ data })), { executable,
            signal: helper.signal }).catch(() => undefined).finally(() => clearTimeout(helperTimer));
          void checksums.then(reply => {
            if (!finished && !signal.aborted) worker.postMessage(reply);
          });
          return;
        }
        if (result.error) reject(invalid(result.error));
        else resolve(result);
      });
      worker.once("error", stopped);
      worker.once("exit", () => {
        clearTimeout(timer);
        signal.removeEventListener("abort", abort);
        stopped();
      });
      signal.addEventListener("abort", abort, { once: true });
      if (signal.aborted) abort();
    });
  } finally {
    finished = true;
    helper.abort();
    await worker.terminate().catch(() => {});
    await checksums;
  }
}

let active = 0;
async function parse(raw, type, signal) {
  signal.throwIfAborted();
  if (raw.byteLength > maxBytes(type)) throw tooLarge(type);
  if (active >= 2) throw invalid("Two attachment previews are already loading. Try again shortly.");
  active += 1;
  try {
    const executable = type === "zip" && zipDirectoryExecutable();
    let deadline;
    if (executable) {
      deadline = performance.now() + PREVIEW_MS;
      const reply = await rustDirectory(raw, executable, signal);
      signal.throwIfAborted();
      if (performance.now() >= deadline) throw invalid(previewTimeout);
      if (reply?.error) throw invalid(reply.error);
      if (reply) return reply;
    }
    return await parseInWorker(raw, type, signal, deadline);
  } finally {
    active -= 1;
  }
}

if (!isMainThread && require.main === module) {
  const { data, type, useHelper } = workerData;
  void (async () => {
    try { parentPort.postMessage(type === "zip" ? await directory(Buffer.from(data.buffer), useHelper) : table(data, type)); }
    catch (error) { parentPort.postMessage({ error: error?.code === "invalid-data-preview" ? error.message : "This attachment could not be previewed." }); }
  })();
}

module.exports = { kind, maxBytes, parse, tooLarge };

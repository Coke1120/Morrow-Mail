"use strict";

const { Worker, isMainThread, parentPort, workerData } = require("node:worker_threads");
const kind = require("../../shared/attachment-data-kind");
const { crc32 } = require("./zip-bytes");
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

function unicodeZipPath(extra, nameBytes) {
  let nameCrc;
  for (let cursor = 0; cursor + 4 <= extra.length;) {
    const id = extra.readUInt16LE(cursor);
    const length = extra.readUInt16LE(cursor + 2);
    const start = cursor + 4;
    cursor = start + length;
    if (cursor > extra.length) break;
    if (id !== 0x7075 || length <= 5 || extra[start] !== 1) continue;
    nameCrc ??= crc32(nameBytes);
    if (extra.readUInt32LE(start + 1) !== nameCrc) continue;
    try {
      const path = zipPathUtf8.decode(extra.subarray(start + 5, cursor));
      if (!path.startsWith("\uFEFF") && !path.includes("\0")) return path;
    } catch {
      // Invalid Unicode metadata does not invalidate the original entry name.
    }
  }
  return null;
}

function directory(raw) {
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
  const entries = [];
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
    const nameBytes = raw.subarray(nameStart, extraStart);
    const unicodeName = unicodeZipPath(raw.subarray(extraStart, extraEnd), nameBytes);
    let name;
    try { name = unicodeName ?? (flags & 0x800 ? utf8.decode(nameBytes) : require("iconv-lite").decode(nameBytes, "cp437")); }
    catch { throw invalid(invalidZip); }
    if (!name || name.includes("\0")) throw invalid(invalidZip);
    entries.push({ name, bytes });
    cursor = next;
  }
  if (cursor !== end) throw invalid(invalidZip);
  return { type: "zip", entries };
}

let active = 0;
async function parse(raw, type, signal) {
  signal.throwIfAborted();
  if (raw.byteLength > maxBytes(type)) throw tooLarge(type);
  if (active >= 2) throw invalid("Two attachment previews are already loading. Try again shortly.");
  const data = Uint8Array.from(raw);
  const worker = new Worker(__filename, { workerData: { data, type }, transferList: [data.buffer],
    resourceLimits: { maxOldGenerationSizeMb: 64, stackSizeMb: 4 } });
  active += 1;
  try {
    return await new Promise((resolve, reject) => {
      const stopped = () => reject(invalid("The attachment preview did not finish. Try again."));
      const timer = setTimeout(stopped, 4000);
      const abort = () => reject(signal.reason);
      worker.once("message", result => result.error ? reject(invalid(result.error)) : resolve(result));
      worker.once("error", stopped);
      worker.once("exit", () => {
        clearTimeout(timer);
        signal.removeEventListener("abort", abort);
        stopped();
      });
      signal.addEventListener("abort", abort, { once: true });
    });
  } finally {
    await worker.terminate().catch(() => {});
    active -= 1;
  }
}

if (!isMainThread && require.main === module) {
  const { data, type } = workerData;
  try { parentPort.postMessage(type === "zip" ? directory(Buffer.from(data.buffer)) : table(data, type)); }
  catch (error) { parentPort.postMessage({ error: error?.code === "invalid-data-preview" ? error.message : "This attachment could not be previewed." }); }
}

module.exports = { kind, maxBytes, parse, tooLarge };

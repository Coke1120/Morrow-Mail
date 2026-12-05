"use strict";

const { spawnSync } = require("node:child_process");
const { isAbsolute } = require("node:path");
const libmime = require("libmime");

const MAX_BYTES = 256 * 1024;
const MARKER = Buffer.from("MD1:");
const UTF8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

function run(args, input) {
  const executable = process.env.MORROW_RUST_MIME_DECODE;
  if (!executable || !isAbsolute(executable) || executable.includes("\0") || input.length > MAX_BYTES) return;

  try {
    const result = spawnSync(executable, args, {
      input, env: {}, stdio: ["pipe", "pipe", "ignore"], windowsHide: true,
      timeout: 200, killSignal: "SIGKILL", maxBuffer: 3 * MAX_BYTES + 5,
    });
    if (result.error || result.status !== 0) return;
    const output = result.stdout;
    const flag = output[4];
    if (!output.subarray(0, MARKER.length).equals(MARKER) || (flag !== 48 && flag !== 49)
        || output.length > 5 + 3 * input.length) return;
    return { text: UTF8.decode(output.subarray(5)), lossy: flag === 49 };
  } catch {
    // Unsupported input or an unusable response falls back to the established decoder.
  }
}

function decodeBytes(bytes, normalizedCharset) {
  if (!Buffer.isBuffer(bytes) || !["UTF-8", "windows-1252"].includes(normalizedCharset)) return;
  const result = run(["body", normalizedCharset], bytes);
  if (result) return { ...result, unsupported: false, uncertain: false };
}

function decodeHeader(value) {
  if (process.env.MORROW_RUST_MIME_DECODE && typeof value === "string"
      && value.length <= MAX_BYTES && !/[^\t\r\n -~]/.test(value) && value.includes("=?")) {
    const result = run(["header"], Buffer.from(value));
    if (result && !result.lossy) return result.text;
  }
  return libmime.decodeWords(value);
}

module.exports = { decodeBytes, decodeHeader };

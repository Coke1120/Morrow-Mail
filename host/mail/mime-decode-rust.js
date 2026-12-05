"use strict";

const { spawnSync } = require("node:child_process");
const { statSync } = require("node:fs");
const { isAbsolute, join } = require("node:path");
const libmime = require("libmime");

const MAX_BYTES = 256 * 1024;
const MARKER = Buffer.from("MD1:");
const UTF8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

function mimeDecodeExecutable() {
  const configured = process.env.MORROW_RUST_MIME_DECODE;
  if (configured !== undefined) return isAbsolute(configured) && !configured.includes("\0") ? configured : undefined;
  if (!process.versions.electron || !isAbsolute(process.resourcesPath || "") || !require("electron").app.isPackaged) return;

  const name = process.platform === "win32" ? "morrow-mime-decode.exe" : "morrow-mime-decode";
  const bundled = join(process.resourcesPath, "morrow-rust", name);
  try {
    if (statSync(bundled, { throwIfNoEntry: false })?.isFile()) return bundled;
  } catch {
    // An inaccessible bundled helper leaves the JavaScript fallback in charge.
  }
}

function run(args, input) {
  if (input.length > MAX_BYTES) return;
  const executable = mimeDecodeExecutable();
  if (!executable) return;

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
  if (typeof value === "string"
      && value.length <= MAX_BYTES && !/[^\t\r\n -~]/.test(value) && value.includes("=?")) {
    const result = run(["header"], Buffer.from(value));
    if (result && !result.lossy) return result.text;
  }
  return libmime.decodeWords(value);
}

module.exports = { decodeBytes, decodeHeader };

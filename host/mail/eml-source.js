"use strict";

const fs = require("node:fs");
const { recognizeHeaders } = require("./eml-rust");

function recognizeHeadersJs(bytes, complete) {
  const preview = bytes.toString("latin1");
  const separator = /\r?\n\r?\n/.exec(preview);
  // A header-only original may omit the separator if its last line is complete.
  if (!separator && (!complete || !preview.endsWith("\r\n"))) return false;
  const headerEnd = separator ? separator.index : preview.length - 2;
  const headers = preview.slice(0, headerEnd).replace(/\r?\n[ \t]+/g, " ").split(/\r?\n/);
  return headers.every(line => /^[!-9;-~]+:/.test(line) && !/[\0\r]/.test(line))
    && headers.some(line => /^(?:from|date|subject|message-id|to):/i.test(line));
}

async function readEml(source, limits, stamp, check, signal) {
  const invalid = { failure: "Invalid or incomplete EML headers. The source file was unchanged." };
  if (!source.size) return invalid;
  if (source.size > limits.message) return { failure: "EML exceeds the 32 MiB message limit." };
  const changed = { failure: "The selected EML changed or became unavailable. Select it again to import the current file." };
  const matches = stat => stat.isFile() && stamp(stat) === source.sourceStamp;
  try {
    if (!matches(await fs.promises.lstat(source.source))) return changed;
    const handle = await fs.promises.open(source.source,
      fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW || 0) | (fs.constants.O_NONBLOCK || 0));
    try {
      if (!matches(await handle.stat())) return changed;
      const raw = Buffer.allocUnsafe(source.size);
      let position = 0;
      while (position < raw.length) {
        check();
        const { bytesRead } = await handle.read(raw, position, Math.min(limits.chunk, raw.length - position), position);
        if (!bytesRead) return changed;
        position += bytesRead;
      }
      if (!matches(await handle.stat()) || !matches(await fs.promises.lstat(source.source))) return changed;
      const preview = raw.subarray(0, limits.headers);
      const complete = preview.length === raw.length;
      const native = recognizeHeaders(preview, complete, signal);
      let recognized;
      if (native) {
        recognized = await native;
        check();
        // The selector must still refer to the same file after waiting on Rust.
        if (!matches(await handle.stat()) || !matches(await fs.promises.lstat(source.source))) return changed;
        check();
      }
      if (!(recognized ?? recognizeHeadersJs(preview, complete))) return invalid;
      return { raw };
    } finally { await handle.close(); }
  } catch (failure) {
    if (failure.code === "mbox_cancelled") throw failure;
    return changed;
  }
}

module.exports = { readEml };

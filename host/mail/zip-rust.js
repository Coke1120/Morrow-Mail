"use strict";

const { execFile } = require("node:child_process");
const { isAbsolute } = require("node:path");
const { pipeline } = require("node:stream/promises");

// One helper per archive. Only the file count, byte lengths and bytes cross stdio.
async function zipChecksums(files, { executable = process.env.MORROW_RUST_ZIP_CRC32, signal } = {}) {
  if (!executable || !isAbsolute(executable) || !files.length || signal?.aborted) return;

  const integer = value => {
    const bytes = Buffer.alloc(4);
    bytes.writeUInt32LE(value);
    return bytes;
  };
  function* frames() {
    yield integer(files.length);
    for (const { data } of files) {
      yield integer(data.length);
      if (data.length) yield data;
    }
  }

  let child;
  const response = new Promise((resolve, reject) => {
    child = execFile(executable, [], {
      encoding: "buffer", maxBuffer: files.length * 4, timeout: 10_000, killSignal: "SIGKILL", windowsHide: true,
    }, (error, stdout) => error ? reject(error) : resolve(stdout));
  });
  const stop = () => child?.kill("SIGKILL");
  signal?.addEventListener("abort", stop, { once: true });
  let written, read;
  try {
    [written, read] = await Promise.allSettled([child ? pipeline(frames(), child.stdin) : null, response]);
  } finally {
    signal?.removeEventListener("abort", stop);
  }
  if (written.status === "fulfilled" && read.status === "fulfilled" && read.value.length === files.length * 4) {
    return files.map((_, index) => read.value.readUInt32LE(index * 4));
  }
}

module.exports = { zipChecksums };

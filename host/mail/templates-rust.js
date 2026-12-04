"use strict";

const { execFile } = require("node:child_process");
const { isAbsolute } = require("node:path");

const MAX_BYTES = 32 * 1024 * 1024;
let busy = false;

function listWithRust(executable, snapshot, fallback) {
  if (!executable || !isAbsolute(executable) || busy) return fallback();
  const input = JSON.stringify(snapshot);
  if (Buffer.byteLength(input) > MAX_BYTES) return fallback();

  busy = true;
  return new Promise(resolve => {
    const child = execFile(executable, [], {
      env: {}, timeout: 2000, killSignal: "SIGKILL", maxBuffer: MAX_BYTES, windowsHide: true,
    }, (error, output) => {
      busy = false;
      if (!error) {
        try {
          const reply = JSON.parse(output);
          if (typeof reply?.success === "boolean") return resolve(reply);
        } catch { /* use the captured JavaScript reply */ }
      }
      resolve(fallback());
    });
    child.stdin.on("error", () => {});
    child.stdin.end(input);
  });
}

module.exports = { listWithRust };

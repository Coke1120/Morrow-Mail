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
          if (reply?.success === true && Array.isArray(reply.data) && reply.data.every(row =>
            typeof row?.id === "string" && typeof row.name === "string" &&
            typeof row.subject === "string" && typeof row.htmlBody === "string"
          )) return resolve(reply);
          const failure = reply?.error;
          if (reply?.success === false && typeof failure?.code === "string" &&
            typeof failure.message === "string" && failure.status === 0 && failure.retryable === false
          ) return resolve(reply);
        } catch { /* use the captured JavaScript reply */ }
      }
      resolve(fallback());
    });
    child.stdin.on("error", () => {});
    child.stdin.end(input);
  });
}

module.exports = { listWithRust };
